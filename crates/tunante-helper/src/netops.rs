//! Network sources as the apps manage them: add, edit, remove, test, list,
//! refresh, pins. UI-agnostic and shared by the desktop and Android; each app
//! only adds its own draining of [`NetOps::drain`] and its settings.
//!
//! The data types are compiled without the `net` feature too, so an app built
//! without it can keep the same signatures behind a stub.

/// The add/edit dialog's fields. Empty strings mean "not set".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceForm {
    /// "webdav" | "sftp"
    pub kind: String,
    pub name: String,
    pub url: String,
    pub username: String,
    /// WebDAV or SFTP password. On edit, empty keeps the stored one.
    pub password: String,
    /// Store the secret durably; otherwise it lives in memory until exit.
    pub remember: bool,
    /// "password" | "key" | "agent" | "none"
    pub auth: String,
    pub key_path: String,
    pub passphrase: String,
    /// SFTP: accepted host key fingerprint.
    pub host_key: String,
    /// WebDAV: accepted leaf certificate fingerprint.
    pub tls_pin: String,
    pub allow_plain_http: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StateKind {
    Online,
    #[default]
    Busy,
    Offline,
    Error,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceView {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub url: String,
    /// "conectado", "conectando…", "indexando 62 %", "sin conexión", "error: …"
    pub state_text: String,
    pub state_kind: StateKind,
    pub track_count: i64,
    pub mirror_root: String,
    /// Folders held back because the server shows them empty or gone.
    pub held: Vec<HeldView>,
    /// "N carpetas ya no están en el servidor" / "La carpeta está vacía…", or "".
    pub held_text: String,
    pub refreshing: bool,
}

/// A folder whose tracks are kept although the server no longer shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeldView {
    /// Relative remote dir; "" is the source root.
    pub remote_dir: String,
    pub track_files: usize,
    /// Missing from its parent's listing, rather than listing zero entries.
    pub vanished: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TestResult {
    pub ok: bool,
    /// Spanish, ready to show: "Conectado: 14 carpetas y 312 ficheros en /música/vgm".
    pub message: String,
    /// SFTP: the key to show in the trust panel (new or changed).
    pub host_key_fingerprint: Option<String>,
    /// WebDAV: the refused certificate's fingerprint.
    pub tls_fingerprint: Option<String>,
    /// The panel with "Confiar y continuar" should be shown.
    pub needs_trust: bool,
    /// The key changed since it was accepted: the panel is shown in red.
    pub changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSaved {
    pub id: String,
    /// The secret went to Tunante's own file, not the system keyring.
    pub secret_in_file: bool,
}

/// What finished on a worker since the last [`NetOps::drain`].
#[derive(Debug, Clone)]
pub enum OpsEvent {
    /// A refresh ended. `message` is a Spanish summary or the error.
    Indexed { id: String, ok: bool, message: String },
    Test(TestResult),
}

#[cfg(feature = "net")]
pub use imp::*;

#[cfg(feature = "net")]
mod imp {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc, Mutex, MutexGuard};
    use std::time::{Duration, Instant};

    use tunante_core::db::net::NetSourceRow;
    use tunante_core::db::Database;
    use tunante_core::i18n::tr;
    use tunante_net::cache::{ConnState, NetCache};
    use tunante_net::secrets::{self, StoredIn};
    use tunante_net::source::parse_sftp_url;
    use tunante_net::{Auth, Kind, NetError, SourceConfig};

    use super::*;
    use crate::scan_remote::{self, EMPTY_ROOT};
    use crate::ProbeOpts;

    /// A failed or offline attempt is not retried by the timer before this.
    const RETRY_GAP: Duration = Duration::from_secs(60);

    trait LockExt<T> {
        fn lock_(&self) -> MutexGuard<'_, T>;
    }

    impl<T> LockExt<T> for Mutex<T> {
        fn lock_(&self) -> MutexGuard<'_, T> {
            self.lock().unwrap_or_else(|e| e.into_inner())
        }
    }

    #[derive(Default)]
    struct OpsState {
        running: HashMap<String, Arc<AtomicBool>>,
        held: HashMap<String, Vec<HeldView>>,
        last_try: HashMap<String, Instant>,
        last_done: HashMap<String, Instant>,
    }

    /// Cheap to clone; every clone is the same controller.
    #[derive(Clone)]
    pub struct NetOps {
        cache: NetCache,
        dbfile: PathBuf,
        probe_opts: fn(&Database) -> ProbeOpts,
        state: Arc<Mutex<OpsState>>,
        tx: mpsc::Sender<OpsEvent>,
        rx: Arc<Mutex<mpsc::Receiver<OpsEvent>>>,
    }

    impl NetOps {
        /// `dbfile` is opened again by each worker; `probe_opts` reads the
        /// app's probe settings from that connection.
        pub fn new(cache: NetCache, dbfile: &Path, probe_opts: fn(&Database) -> ProbeOpts) -> NetOps {
            let (tx, rx) = mpsc::channel();
            NetOps {
                cache,
                dbfile: dbfile.to_path_buf(),
                probe_opts,
                state: Arc::default(),
                tx,
                rx: Arc::new(Mutex::new(rx)),
            }
        }

        pub fn cache(&self) -> &NetCache {
            &self.cache
        }

        /// Everything that finished since the last call.
        pub fn drain(&self) -> Vec<OpsEvent> {
            let rx = self.rx.lock_();
            rx.try_iter().collect()
        }

        // ------------------------------------------------------------ sources

        pub fn add_source(&self, db: &Database, form: &SourceForm) -> Result<SourceSaved, String> {
            let (cfg, secret) = form_config(form)?;
            let id = uuid::Uuid::new_v4().to_string();
            let mirror_root = self.cache.mirror_root_for(&id);
            std::fs::create_dir_all(&mirror_root).map_err(|e| e.to_string())?;
            let mirror_root = mirror_root.to_string_lossy().to_string();
            let secret_in_file = save_secret(&id, secret.as_deref(), form.remember, false)?;
            let row = NetSourceRow {
                id: id.clone(),
                name: display_name(form, &cfg),
                kind: cfg.kind.as_str().to_string(),
                url: cfg.url.clone(),
                username: cfg.username.clone(),
                auth: cfg.auth.as_str().to_string(),
                key_path: cfg.key_path.clone(),
                secret_ref: (secret.is_some() && form.remember).then(|| id.clone()),
                host_key: cfg.host_key.clone(),
                tls_pin: cfg.tls_pin.clone(),
                allow_plain_http: cfg.allow_plain_http,
                mirror_root: mirror_root.clone(),
                ..Default::default()
            };
            let saved = (|| -> Result<(), String> {
                db.upsert_net_source(&row).map_err(|e| e.to_string())?;
                // Never watched: the mirror changes under the cache, not the user.
                db.add_monitored_folder(&id, &mirror_root).map_err(|e| e.to_string())?;
                db.toggle_folder_watching(&id, false).map_err(|e| e.to_string())?;
                db.invalidate_classifier_everywhere().map_err(|e| e.to_string())
            })();
            if let Err(e) = saved {
                let _ = db.delete_net_source(&id);
                secrets::delete(&id);
                let _ = std::fs::remove_dir_all(&mirror_root);
                return Err(e);
            }
            self.cache.reload_sources();
            self.refresh(&id);
            Ok(SourceSaved { id, secret_in_file })
        }

        pub fn update_source(&self, db: &Database, id: &str, form: &SourceForm) -> Result<SourceSaved, String> {
            let old = db
                .net_source(id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| tr("Esa carpeta de red ya no existe"))?;
            let (cfg, secret) = form_config(form)?;
            // An empty password field on edit keeps whatever secret the source has.
            let keep_secret = secret.is_none() && needs_secret(cfg.auth);
            let secret_in_file = if keep_secret {
                false
            } else {
                save_secret(id, secret.as_deref(), form.remember, true)?
            };
            let row = NetSourceRow {
                name: display_name(form, &cfg),
                kind: cfg.kind.as_str().to_string(),
                url: cfg.url.clone(),
                username: cfg.username.clone(),
                auth: cfg.auth.as_str().to_string(),
                key_path: cfg.key_path.clone(),
                secret_ref: if keep_secret {
                    old.secret_ref.clone()
                } else {
                    (secret.is_some() && form.remember).then(|| id.to_string())
                },
                host_key: cfg.host_key.clone(),
                tls_pin: cfg.tls_pin.clone(),
                allow_plain_http: cfg.allow_plain_http,
                last_error: None,
                ..old.clone()
            };
            db.upsert_net_source(&row).map_err(|e| e.to_string())?;
            if row.name != old.name {
                // The classifier names a mirror root after its source.
                let _ = db.invalidate_classifier_everywhere();
            }
            self.cache.reload_sources();
            self.cache.reset(id);
            self.refresh(id);
            Ok(SourceSaved { id: id.to_string(), secret_in_file })
        }

        /// The form to edit a source with; secrets are left empty.
        pub fn source_form(&self, db: &Database, id: &str) -> Option<SourceForm> {
            let r = db.net_source(id).ok().flatten()?;
            Some(SourceForm {
                kind: r.kind,
                name: r.name,
                url: r.url,
                username: r.username,
                remember: r.secret_ref.is_some(),
                auth: r.auth,
                key_path: r.key_path.unwrap_or_default(),
                host_key: r.host_key.unwrap_or_default(),
                tls_pin: r.tls_pin.unwrap_or_default(),
                allow_plain_http: r.allow_plain_http,
                ..Default::default()
            })
        }

        /// Removes the source, its tracks (no keep list), its secret and its
        /// mirror directory.
        pub fn remove_source(&self, db: &Database, id: &str) -> Result<(), String> {
            let row = db.net_source(id).map_err(|e| e.to_string())?;
            {
                let mut st = self.state.lock_();
                if let Some(c) = st.running.remove(id) {
                    c.store(true, Ordering::Relaxed);
                }
                st.held.remove(id);
                st.last_try.remove(id);
                st.last_done.remove(id);
            }
            db.delete_net_source(id).map_err(|e| e.to_string())?;
            secrets::delete(id);
            if let Some(row) = row {
                let dir = PathBuf::from(&row.mirror_root);
                // Only ever a directory strictly inside the mirror.
                if dir.starts_with(self.cache.root()) && dir != self.cache.root() {
                    let _ = std::fs::remove_dir_all(&dir);
                }
            }
            self.cache.reload_sources();
            Ok(())
        }

        pub fn list_sources(&self, db: &Database) -> Vec<SourceView> {
            let rows = db.net_sources().unwrap_or_default();
            let st = self.state.lock_();
            rows.into_iter()
                .map(|r| {
                    let state = self.cache.state(&r.id);
                    let (state_text, state_kind) = state_words(&state);
                    let held = st.held.get(&r.id).cloned().unwrap_or_default();
                    SourceView {
                        held_text: held_words(&held),
                        held,
                        refreshing: st.running.contains_key(&r.id),
                        track_count: db.count_tracks_under(&r.mirror_root).unwrap_or(0),
                        id: r.id,
                        name: r.name,
                        kind: r.kind,
                        url: r.url,
                        state_text,
                        state_kind,
                        mirror_root: r.mirror_root,
                    }
                })
                .collect()
        }

        // ------------------------------------------------------------ test

        /// Connect and list the root, on a worker; the answer arrives as
        /// [`OpsEvent::Test`].
        pub fn start_test(&self, form: SourceForm) {
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                let _ = tx.send(OpsEvent::Test(test_connection(&form)));
            });
        }

        // ------------------------------------------------------------ refresh

        pub fn is_refreshing(&self, id: &str) -> bool {
            self.state.lock_().running.contains_key(id)
        }

        pub fn any_refreshing(&self) -> bool {
            !self.state.lock_().running.is_empty()
        }

        /// Index a source on its own thread and connection. Ignored while one
        /// runs for it.
        pub fn refresh(&self, id: &str) {
            let cancel = Arc::new(AtomicBool::new(false));
            {
                let mut st = self.state.lock_();
                if st.running.contains_key(id) {
                    return;
                }
                st.running.insert(id.to_string(), cancel.clone());
                st.last_try.insert(id.to_string(), Instant::now());
            }
            let ops = self.clone();
            let id = id.to_string();
            std::thread::spawn(move || {
                let result = match Database::new(&ops.dbfile) {
                    Ok(db) => {
                        let opts = (ops.probe_opts)(&db);
                        scan_remote::scan_remote(&db, &ops.cache, &id, &opts, &cancel, |_, _| {})
                    }
                    Err(e) => Err(e.to_string()),
                };
                if !cancel.load(Ordering::Relaxed) {
                    ops.cache.recompute_pins(&id);
                }
                let (ok, message) = {
                    let mut st = ops.state.lock_();
                    st.running.remove(&id);
                    if !ops.cache.source_ids().contains(&id) {
                        // Removed while it ran.
                        return;
                    }
                    match &result {
                        Ok(s) => {
                            if !s.cancelled {
                                st.last_done.insert(id.clone(), Instant::now());
                            }
                            let held: Vec<HeldView> = s
                                .held_dirs
                                .iter()
                                .map(|h| HeldView {
                                    remote_dir: h.remote_dir.clone(),
                                    track_files: h.track_files,
                                    vanished: h.vanished,
                                })
                                .collect();
                            st.held.insert(id.clone(), held);
                            (true, summary_words(s))
                        }
                        Err(e) if e.starts_with(EMPTY_ROOT) => {
                            let n = e
                                .rsplit("; ")
                                .next()
                                .and_then(|t| t.split(' ').next())
                                .and_then(|n| n.parse().ok())
                                .unwrap_or(0);
                            st.held.insert(
                                id.clone(),
                                vec![HeldView { remote_dir: String::new(), track_files: n, vanished: false }],
                            );
                            (false, tr("La carpeta está vacía en el servidor"))
                        }
                        Err(e) => (false, e.clone()),
                    }
                };
                let _ = ops.tx.send(OpsEvent::Indexed { id, ok, message });
            });
        }

        /// Stop a running refresh (the source stays as it was listed so far).
        pub fn cancel_refresh(&self, id: &str) {
            if let Some(c) = self.state.lock_().running.get(id) {
                c.store(true, Ordering::Relaxed);
            }
        }

        /// Retry an offline or failed source now.
        pub fn retry(&self, id: &str) {
            match self.cache.state(id) {
                ConnState::Offline(_) => self.cache.retry(id),
                ConnState::Error(_) => self.cache.reset(id),
                _ => {}
            }
            self.refresh(id);
        }

        /// The periodic part: reconnect backoff, and a refresh per source at
        /// startup and then every `interval` (`None`: only at startup).
        pub fn tick(&self, interval: Option<Duration>) {
            self.cache.tick();
            let now = Instant::now();
            let due: Vec<String> = {
                let st = self.state.lock_();
                self.cache
                    .source_ids()
                    .into_iter()
                    .filter(|id| {
                        if st.running.contains_key(id) {
                            return false;
                        }
                        let state = self.cache.state(id);
                        if matches!(state, ConnState::Error(_)) {
                            return false;
                        }
                        let Some(tried) = st.last_try.get(id) else { return true };
                        if !matches!(state, ConnState::Online) || now.duration_since(*tried) < RETRY_GAP {
                            return false;
                        }
                        match st.last_done.get(id) {
                            // Came back after a failed attempt.
                            None => true,
                            Some(done) => interval.is_some_and(|i| now.duration_since(*done) >= i),
                        }
                    })
                    .collect()
            };
            for id in due {
                self.refresh(&id);
            }
        }

        pub fn held_dirs(&self, id: &str) -> Vec<HeldView> {
            self.state.lock_().held.get(id).cloned().unwrap_or_default()
        }

        /// Remove every held folder of a source after the user confirmed.
        pub fn confirm_remove_held(&self, db: &Database, id: &str) -> Result<usize, String> {
            if self.is_refreshing(id) {
                return Err(tr("Espera a que termine la actualización"));
            }
            let dirs: Vec<String> = self.held_dirs(id).into_iter().map(|h| h.remote_dir).collect();
            if dirs.is_empty() {
                return Ok(0);
            }
            let n = scan_remote::confirm_remove_dirs(db, id, &dirs)?;
            self.state.lock_().held.remove(id);
            self.cache.reload_index(id);
            Ok(n)
        }

        // ------------------------------------------------------------ pins

        pub fn pin_track(&self, path: &str) {
            if let Some(src) = self.cache.source_of(path) {
                self.cache.pin(&src, "track", path);
            }
        }

        pub fn unpin_track(&self, path: &str) {
            if let Some(src) = self.cache.source_of(path) {
                self.cache.unpin(&src, "track", path);
            }
        }

        /// A mirror folder (or a source's mirror root) kept offline.
        pub fn pin_folder(&self, dir: &str) {
            if let Some((src, kind, target)) = self.folder_target(dir) {
                self.cache.pin(&src, kind, &target);
            }
        }

        pub fn unpin_folder(&self, dir: &str) {
            if let Some((src, kind, target)) = self.folder_target(dir) {
                self.cache.unpin(&src, kind, &target);
            }
        }

        pub fn is_folder_pinned(&self, dir: &str) -> bool {
            self.folder_target(dir)
                .map(|(src, kind, target)| {
                    self.cache.pins(&src).iter().any(|(k, t)| k == kind && *t == target)
                })
                .unwrap_or(false)
        }

        pub fn is_track_pinned(&self, path: &str) -> bool {
            self.cache
                .source_of(path)
                .map(|src| self.cache.pins(&src).iter().any(|(k, t)| k == "track" && t == path))
                .unwrap_or(false)
        }

        /// Download every file of one mirror folder ("Descargar carpeta").
        pub fn fetch_folder(&self, dir: &str) {
            if let Some((src, _, target)) = self.folder_target(dir) {
                self.cache.fetch_dir(&src, &target);
            }
        }

        pub fn clear_cache(&self) {
            self.cache.clear();
        }

        pub fn clear_source_cache(&self, id: &str) {
            self.cache.clear_source(id);
        }

        /// (cached bytes, of which pinned, cap bytes; 0 = no cap).
        pub fn usage(&self) -> (u64, u64, u64) {
            let (cached, pinned) = self.cache.usage();
            (cached, pinned, self.cache.cap_bytes())
        }

        /// (source, pin kind, target) of a mirror folder: "source" with ""
        /// for a mirror root, else "dir" with its remote dir.
        fn folder_target(&self, dir: &str) -> Option<(String, &'static str, String)> {
            let dir = dir.trim_end_matches(['/', '\\']);
            let src = self.cache.source_of(dir)?;
            let db = self.cache.db();
            let row = db.net_source(&src).ok().flatten()?;
            let root = Path::new(&row.mirror_root);
            if Path::new(dir) == root {
                return Some((src, "source", String::new()));
            }
            let rel = Path::new(dir).strip_prefix(root).ok()?;
            let remote = db
                .net_dirs(&src)
                .ok()?
                .into_iter()
                .find(|d| Path::new(&d.mirror_dir) == rel)?
                .remote_dir;
            Some((src, "dir", remote))
        }
    }

    /// Connect, ping and list the root. Blocking.
    pub fn test_connection(form: &SourceForm) -> TestResult {
        let (cfg, secret) = match form_config(form) {
            Ok(v) => v,
            Err(message) => return TestResult { message, ..Default::default() },
        };
        let result = tunante_net::connect(&cfg, secret.as_deref()).and_then(|fs| {
            fs.ping()?;
            fs.list("")
        });
        match result {
            Ok(entries) => {
                let dirs = entries.iter().filter(|e| e.is_dir).count();
                let files = entries.len() - dirs;
                TestResult {
                    ok: true,
                    message: tr("Conectado: {} carpetas y {} ficheros en {}")
                        .replacen("{}", &dirs.to_string(), 1)
                        .replacen("{}", &files.to_string(), 1)
                        .replacen("{}", &remote_path(&cfg), 1),
                    ..Default::default()
                }
            }
            Err(e) => {
                let mut r = TestResult { message: error_words(&e), ..Default::default() };
                match e {
                    NetError::HostKeyUnknown { fingerprint } => {
                        r.host_key_fingerprint = Some(fingerprint);
                        r.needs_trust = true;
                    }
                    NetError::HostKeyMismatch { got, .. } => {
                        r.host_key_fingerprint = Some(got);
                        r.needs_trust = true;
                        r.changed = true;
                    }
                    NetError::Tls { fingerprint: Some(fp), .. } => {
                        r.changed = cfg.tls_pin.is_some();
                        r.tls_fingerprint = Some(fp);
                        r.needs_trust = true;
                    }
                    _ => {}
                }
                r
            }
        }
    }

    /// Whether secrets will go to Tunante's own file (no keyring here).
    pub fn secrets_go_to_file() -> bool {
        !secrets::keyring_available()
    }

    fn some(s: &str) -> Option<String> {
        let s = s.trim();
        (!s.is_empty()).then(|| s.to_string())
    }

    fn needs_secret(auth: Auth) -> bool {
        matches!(auth, Auth::Password | Auth::Key)
    }

    /// The backend config and the secret the form carries.
    fn form_config(form: &SourceForm) -> Result<(SourceConfig, Option<String>), String> {
        let kind = Kind::parse(&form.kind).ok_or_else(|| tr("Elige WebDAV o SFTP"))?;
        let url = form.url.trim().to_string();
        let mut username = form.username.trim().to_string();
        match kind {
            Kind::Webdav => {
                let lower = url.to_ascii_lowercase();
                if lower.starts_with("http://") {
                    if !form.allow_plain_http {
                        return Err(tr(
                            "http:// envía la contraseña sin cifrar: usa https:// o marca «Permitir HTTP sin cifrar»",
                        ));
                    }
                } else if !lower.starts_with("https://") {
                    return Err(tr("La dirección tiene que empezar por https://"));
                }
            }
            Kind::Sftp => {
                let parsed = parse_sftp_url(&url)
                    .ok_or_else(|| tr("La dirección tiene que ser sftp://servidor[:puerto]/carpeta"))?;
                if username.is_empty() {
                    username = parsed.user.unwrap_or_default();
                }
                if username.is_empty() {
                    return Err(tr("Falta el usuario"));
                }
            }
        }
        let auth = match kind {
            Kind::Webdav if form.auth == "none" => Auth::None,
            Kind::Webdav => Auth::Password,
            Kind::Sftp => match Auth::parse(&form.auth) {
                Auth::None => Auth::Password,
                a => a,
            },
        };
        if auth == Auth::Key && form.key_path.trim().is_empty() {
            return Err(tr("Elige el fichero de la clave privada"));
        }
        let secret = match auth {
            Auth::Password => some(&form.password),
            Auth::Key => (!form.passphrase.is_empty()).then(|| form.passphrase.clone()),
            _ => None,
        };
        let cfg = SourceConfig {
            kind,
            url,
            username,
            auth,
            key_path: (auth == Auth::Key).then(|| some(&form.key_path)).flatten(),
            host_key: (kind == Kind::Sftp).then(|| some(&form.host_key)).flatten(),
            tls_pin: (kind == Kind::Webdav).then(|| some(&form.tls_pin)).flatten(),
            allow_plain_http: kind == Kind::Webdav && form.allow_plain_http,
        };
        Ok((cfg, secret))
    }

    /// Store (or forget) a source's secret; whether it went to the file.
    fn save_secret(id: &str, secret: Option<&str>, remember: bool, editing: bool) -> Result<bool, String> {
        if editing {
            secrets::delete(id);
        }
        let Some(secret) = secret else { return Ok(false) };
        if !remember {
            secrets::set_in_memory(id, secret);
            return Ok(false);
        }
        secrets::store(id, secret).map(|w| w == StoredIn::File)
    }

    fn display_name(form: &SourceForm, cfg: &SourceConfig) -> String {
        if let Some(n) = some(&form.name) {
            return n;
        }
        let rest = cfg.url.split("://").nth(1).unwrap_or(&cfg.url);
        let host = rest.split('/').next().unwrap_or(rest);
        let host = host.rsplit('@').next().unwrap_or(host);
        let last = remote_path(cfg);
        let last = last.trim_end_matches('/').rsplit('/').next().unwrap_or("");
        if last.is_empty() { host.to_string() } else { last.to_string() }
    }

    /// The remote folder the URL points at, decoded: "/música/vgm".
    fn remote_path(cfg: &SourceConfig) -> String {
        if cfg.kind == Kind::Sftp {
            return parse_sftp_url(&cfg.url).map(|u| u.path).unwrap_or_else(|| "/".into());
        }
        let rest = cfg.url.split("://").nth(1).unwrap_or(&cfg.url);
        let path = rest.find('/').map(|i| &rest[i..]).unwrap_or("/");
        let path = path.split(['?', '#']).next().unwrap_or(path);
        percent_decode(path)
    }

    fn percent_decode(s: &str) -> String {
        let b = s.as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'%' && i + 2 < b.len() {
                let hex = |c: u8| (c as char).to_digit(16);
                if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                    out.push((h * 16 + l) as u8);
                    i += 3;
                    continue;
                }
            }
            out.push(b[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    pub fn state_words(state: &ConnState) -> (String, StateKind) {
        match state {
            ConnState::Online => (tr("conectado"), StateKind::Online),
            ConnState::Unknown | ConnState::Connecting => (tr("conectando…"), StateKind::Busy),
            ConnState::Indexing { done, total } if *total > 0 => (
                tr("indexando {} %").replace("{}", &((*done as u64 * 100 / *total as u64).min(100)).to_string()),
                StateKind::Busy,
            ),
            ConnState::Indexing { .. } => (tr("indexando…"), StateKind::Busy),
            ConnState::Offline(_) => (tr("sin conexión"), StateKind::Offline),
            ConnState::Error(e) => (tr("error: {}").replace("{}", &short_error(e)), StateKind::Error),
        }
    }

    /// The error's kind in a few words, for the state chip.
    fn short_error(e: &NetError) -> String {
        match e {
            NetError::Auth => tr("autenticación"),
            NetError::HostKeyMismatch { .. } => tr("clave del servidor cambiada"),
            NetError::HostKeyUnknown { .. } => tr("clave del servidor sin confirmar"),
            NetError::Tls { .. } => tr("certificado no válido"),
            NetError::NotFound => tr("carpeta no encontrada"),
            other => other.to_string(),
        }
    }

    /// The error as a sentence, for the dialog.
    pub fn error_words(e: &NetError) -> String {
        match e {
            NetError::Offline(m) => tr("No se pudo conectar: {}").replace("{}", m),
            NetError::Auth => tr("El servidor no aceptó el usuario o la contraseña"),
            NetError::HostKeyUnknown { .. } => {
                tr("Servidor nuevo: comprueba su huella antes de confiar en él")
            }
            NetError::HostKeyMismatch { expected, .. } => {
                tr("¡La clave del servidor ha cambiado! Se esperaba {}").replace("{}", expected)
            }
            NetError::Tls { reason, .. } => tr("Certificado no válido: {}").replace("{}", reason),
            NetError::NotFound => tr("La carpeta remota no existe"),
            other => tr("Error: {}").replace("{}", &other.to_string()),
        }
    }

    fn held_words(held: &[HeldView]) -> String {
        if held.is_empty() {
            return String::new();
        }
        if held.iter().any(|h| h.remote_dir.is_empty()) {
            let n: usize = held.iter().map(|h| h.track_files).sum();
            return tr("La carpeta está vacía en el servidor. ¿Quitar sus {} pistas?").replace("{}", &n.to_string());
        }
        let vanished = held.iter().filter(|h| h.vanished).count();
        let empty = held.len() - vanished;
        let mut parts = Vec::new();
        if vanished > 0 {
            parts.push(tr("{} carpetas ya no están en el servidor").replace("{}", &vanished.to_string()));
        }
        if empty > 0 {
            parts.push(tr("{} carpetas vacías en el servidor").replace("{}", &empty.to_string()));
        }
        parts.join(" · ")
    }

    fn summary_words(s: &scan_remote::ScanSummary) -> String {
        if s.cancelled {
            return tr("Actualización cancelada");
        }
        let mut msg = tr("{} carpetas y {} ficheros")
            .replacen("{}", &s.dirs_listed.to_string(), 1)
            .replacen("{}", &s.files_listed.to_string(), 1);
        if !s.failed_dirs.is_empty() {
            msg.push_str(&tr(" · {} carpetas no se pudieron leer").replace("{}", &s.failed_dirs.len().to_string()));
        }
        msg
    }
}
