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
    /// The server: WebDAV `https://host/dav/`, SFTP `sftp://host:port`. With
    /// `folder` empty it is taken as the whole source URL.
    pub url: String,
    /// The remote folder on that server, decoded: "/música/vgm".
    pub folder: String,
    /// Editing: an empty secret falls back to this source's stored one for
    /// tests and browsing.
    pub source_id: String,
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
    /// The last refresh found no server index (`.tunante-index`): the
    /// source only has names until files are played.
    pub no_index: bool,
    /// Spanish: what that means and how to create one, or "".
    pub index_text: String,
    /// The server can build its index on request (SFTP, no index).
    pub can_build_index: bool,
    /// "Crear índice en el servidor" is running.
    pub building_index: bool,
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

/// One answer of the remote folder browser.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BrowseResult {
    /// The folder listed, normalized: "/" or "/música/vgm".
    pub dir: String,
    /// Child folder names, sorted case-insensitively.
    pub folders: Vec<String>,
    /// Set on failure; carries the trust fields like a test does.
    pub error: Option<TestResult>,
}

/// What finished on a worker since the last [`NetOps::drain`].
#[derive(Debug, Clone)]
pub enum OpsEvent {
    /// A refresh ended. `message` is a Spanish summary or the error.
    Indexed { id: String, ok: bool, message: String },
    Test(TestResult),
    Browse(BrowseResult),
    /// A source finished being removed (`error` if the database refused).
    Removed { id: String, error: Option<String> },
    /// Held folders were removed: how many tracks went, or the error.
    HeldRemoved { id: String, result: Result<usize, String> },
    /// A cache clear finished, freeing this many bytes.
    CacheCleared { freed: u64 },
    /// Played or pinned files were probed: their rows changed. At most one
    /// every few seconds.
    LibraryChanged,
    /// "Crear índice en el servidor" ended. `message` is Spanish.
    IndexBuilt { id: String, ok: bool, message: String },
}

#[cfg(feature = "net")]
pub use imp::*;

#[cfg(feature = "net")]
mod imp {
    use std::collections::{HashMap, HashSet};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc, Mutex, MutexGuard};
    use std::time::{Duration, Instant};

    use tunante_core::db::net::NetSourceRow;
    use tunante_core::db::Database;
    use tunante_core::i18n::tr;
    use tunante_net::cache::{ConnState, NetCache};
    use tunante_net::secrets::{self, StoredIn};
    use tunante_net::source::{normalize_folder, parse_sftp_url, sftp_url, webdav_folder, webdav_url};
    use tunante_net::{Auth, Kind, NetError, RemoteFs, SourceConfig};

    use super::*;
    use crate::scan_remote::{self, EMPTY_ROOT};
    use crate::ProbeOpts;

    /// A failed or offline attempt is not retried by the timer before this.
    const RETRY_GAP: Duration = Duration::from_secs(60);
    /// A source's track count is recounted at most this often.
    const COUNT_EVERY: Duration = Duration::from_secs(10);
    /// How long a removal waits for the source's refresh to notice its cancel.
    const REMOVE_WAIT: Duration = Duration::from_secs(120);
    /// Probe-on-play reports changed rows at most this often.
    const LIBRARY_EVERY: Duration = Duration::from_secs(5);
    /// How long the server may take to build its index.
    const BUILD_TIMEOUT: Duration = Duration::from_secs(4 * 3600);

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
        /// Being removed on a worker: hidden from every list already.
        removing: HashSet<String>,
        /// (track count, when counted) per source.
        counts: HashMap<String, (i64, Instant)>,
        /// Track paths downloaded for playback or a pin, waiting for a probe.
        probe_queue: Vec<String>,
        probing: bool,
        /// Rows changed by a probe since the last `LibraryChanged`.
        probed_dirty: bool,
        last_library_event: Option<Instant>,
        /// Sources whose server is building its index.
        building: HashSet<String>,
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
            require_folder(form)?;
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
                server_url: server_url(form, &cfg),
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
            require_folder(form)?;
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
                server_url: server_url(form, &cfg),
                last_error: None,
                ..old.clone()
            };
            db.upsert_net_source(&row).map_err(|e| e.to_string())?;
            // Another folder or server: whatever index was read no longer applies.
            if row.url != old.url || row.server_url != old.server_url {
                let _ = db.set_net_source_index_validator(id, None);
            }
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
            let (url, folder) = split_source_url(&r.kind, &r.url, r.server_url.as_deref());
            Some(SourceForm {
                kind: r.kind,
                name: r.name,
                url,
                folder,
                source_id: id.to_string(),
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
        /// mirror directory. Returns at once: the source is hidden now, the
        /// deletion runs on a worker after its refresh stops, and
        /// [`OpsEvent::Removed`] reports the end.
        pub fn remove_source(&self, _db: &Database, id: &str) -> Result<(), String> {
            let running = {
                let mut st = self.state.lock_();
                if !st.removing.insert(id.to_string()) {
                    return Ok(());
                }
                st.held.remove(id);
                st.last_try.remove(id);
                st.last_done.remove(id);
                st.counts.remove(id);
                st.running.get(id).cloned()
            };
            if let Some(c) = running {
                c.store(true, Ordering::Relaxed);
            }
            let ops = self.clone();
            let id = id.to_string();
            std::thread::spawn(move || {
                let error = ops.remove_now(&id).err();
                ops.state.lock_().removing.remove(&id);
                let _ = ops.tx.send(OpsEvent::Removed { id, error });
            });
            Ok(())
        }

        fn remove_now(&self, id: &str) -> Result<(), String> {
            let start = Instant::now();
            while self.is_refreshing(id) && start.elapsed() < REMOVE_WAIT {
                std::thread::sleep(Duration::from_millis(50));
            }
            let db = Database::new(&self.dbfile).map_err(|e| e.to_string())?;
            let row = db.net_source(id).map_err(|e| e.to_string())?;
            db.delete_net_source(id).map_err(|e| e.to_string())?;
            drop(db);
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

        /// Whether a source is being removed (already hidden from lists).
        pub fn is_removing(&self, id: &str) -> bool {
            self.state.lock_().removing.contains(id)
        }

        /// Track counts are cached per source ([`COUNT_EVERY`], or until a
        /// refresh ends); the state lock is never held across the cache or
        /// the database.
        pub fn list_sources(&self, db: &Database) -> Vec<SourceView> {
            let rows = db.net_sources().unwrap_or_default();
            let (removing, held, running, counts, building) = {
                let st = self.state.lock_();
                (
                    st.removing.clone(),
                    st.held.clone(),
                    st.running.keys().cloned().collect::<HashSet<_>>(),
                    st.counts.clone(),
                    st.building.clone(),
                )
            };
            let now = Instant::now();
            let mut fresh = Vec::new();
            let out = rows
                .into_iter()
                .filter(|r| !removing.contains(&r.id))
                .map(|r| {
                    let state = self.cache.state(&r.id);
                    let (state_text, state_kind) = state_words(&state);
                    let held = held.get(&r.id).cloned().unwrap_or_default();
                    let track_count = match counts.get(&r.id) {
                        Some((n, at)) if now.duration_since(*at) < COUNT_EVERY => *n,
                        _ => {
                            let n = db.count_tracks_under(&r.mirror_root).unwrap_or(0);
                            fresh.push((r.id.clone(), n));
                            n
                        }
                    };
                    let no_index = db
                        .net_source_index_validator(&r.id)
                        .ok()
                        .flatten()
                        .is_some_and(|v| v == scan_remote::NO_INDEX);
                    let can_build_index = no_index && r.kind == "sftp";
                    let index_text = if !no_index {
                        String::new()
                    } else if can_build_index {
                        tr("No hay índice en el servidor: solo se ven los nombres hasta que suena cada pista. Pulsa «Crear índice en el servidor», o ejecuta allí «tunante --index <carpeta>».")
                    } else {
                        tr("No hay índice en el servidor: solo se ven los nombres hasta que suena cada pista. Para crearlo, ejecuta «tunante --index <carpeta>» en el equipo que tiene los ficheros; escribe <carpeta>/.tunante-index.")
                    };
                    SourceView {
                        held_text: held_words(&held),
                        held,
                        no_index,
                        index_text,
                        can_build_index,
                        building_index: building.contains(&r.id),
                        refreshing: running.contains(&r.id),
                        track_count,
                        id: r.id,
                        name: r.name,
                        kind: r.kind,
                        url: r.url,
                        state_text,
                        state_kind,
                        mirror_root: r.mirror_root,
                    }
                })
                .collect();
            if !fresh.is_empty() {
                let mut st = self.state.lock_();
                for (id, n) in fresh {
                    st.counts.insert(id, (n, now));
                }
            }
            out
        }

        /// (id, state text, state kind) of every source, cheap: no database.
        pub fn states(&self) -> Vec<(String, String, StateKind)> {
            let removing = self.state.lock_().removing.clone();
            let mut v: Vec<_> = self
                .cache
                .states()
                .into_iter()
                .filter(|(id, _)| !removing.contains(id))
                .map(|(id, s)| {
                    let (t, k) = state_words(&s);
                    (id, t, k)
                })
                .collect();
            v.sort_by(|a, b| a.0.cmp(&b.0));
            v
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

        /// List `dir` on the form's server, on a worker; the answer arrives
        /// as [`OpsEvent::Browse`].
        pub fn start_browse(&self, form: SourceForm, dir: String) {
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                let dir = normalize_folder(&dir);
                let r = match browse_full(&form, &dir) {
                    Ok(folders) => BrowseResult { dir, folders, error: None },
                    Err(e) => BrowseResult { dir, folders: Vec::new(), error: Some(e) },
                };
                let _ = tx.send(OpsEvent::Browse(r));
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
                if st.running.contains_key(id) || st.removing.contains(id) {
                    return;
                }
                st.running.insert(id.to_string(), cancel.clone());
                st.last_try.insert(id.to_string(), Instant::now());
            }
            let ops = self.clone();
            let id = id.to_string();
            std::thread::spawn(move || {
                let result = match Database::new(&ops.dbfile) {
                    Ok(db) => scan_remote::scan_remote(&db, &ops.cache, &id, &cancel, |_, _| {}),
                    Err(e) => Err(e.to_string()),
                };
                match &result {
                    Ok(s) => log::info!(
                        "net scan: refresh of {id} done: {}, {} folders ({} failed), {} files, {} names-only rows, {} from the index{}",
                        match (&s.index_at, s.index_unchanged) {
                            (Some(_), true) => "index unchanged",
                            (Some(_), false) => "index imported",
                            (None, _) => "no index, listed",
                        },
                        s.dirs_listed, s.failed_dirs.len(), s.files_listed, s.stubs_added, s.index_matched,
                        if s.cancelled { ", cancelled" } else { "" }
                    ),
                    Err(e) => log::warn!("net scan: refresh of {id} failed: {e}"),
                }
                if !cancel.load(Ordering::Relaxed) {
                    ops.cache.recompute_pins(&id);
                }
                let gone = !ops.cache.source_ids().contains(&id);
                let (ok, message) = {
                    let mut st = ops.state.lock_();
                    st.running.remove(&id);
                    st.counts.remove(&id);
                    if gone || st.removing.contains(&id) {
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

        /// Probe-on-play: take the track files whose set finished
        /// downloading and probe them from the cached copy, on a worker with
        /// its own connection. Rows that changed are reported as
        /// [`OpsEvent::LibraryChanged`], at most every [`LIBRARY_EVERY`].
        /// [`NetOps::tick`] calls it; an app that skips `tick` calls it alone.
        pub fn probe_played(&self) {
            let fresh = self.cache.take_materialized();
            let start = {
                let mut st = self.state.lock_();
                for p in fresh {
                    if !st.probe_queue.contains(&p) {
                        st.probe_queue.push(p);
                    }
                }
                let due = st.probed_dirty
                    && st.last_library_event.is_none_or(|t| t.elapsed() >= LIBRARY_EVERY);
                if due {
                    st.probed_dirty = false;
                    st.last_library_event = Some(Instant::now());
                    let _ = self.tx.send(OpsEvent::LibraryChanged);
                }
                let start = !st.probing && !st.probe_queue.is_empty();
                if start {
                    st.probing = true;
                }
                start
            };
            if !start {
                return;
            }
            let ops = self.clone();
            std::thread::spawn(move || {
                let db = Database::new(&ops.dbfile).ok();
                loop {
                    let next = {
                        let mut st = ops.state.lock_();
                        if st.probe_queue.is_empty() || db.is_none() {
                            st.probe_queue.clear();
                            st.probing = false;
                            return;
                        }
                        st.probe_queue.remove(0)
                    };
                    let Some(db) = db.as_ref() else { continue };
                    let opts = (ops.probe_opts)(db);
                    if scan_remote::probe_played(db, &ops.cache, &next, &opts) {
                        ops.state.lock_().probed_dirty = true;
                    }
                }
            });
        }

        /// "Crear índice en el servidor": run `tunante --index` on an SFTP
        /// server over the source's own connection, on a worker, then
        /// refresh. [`OpsEvent::IndexBuilt`] reports. Only on the user's press.
        pub fn build_server_index(&self, db: &Database, id: &str) -> Result<(), String> {
            let row = db
                .net_source(id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| tr("Esa carpeta de red ya no existe"))?;
            if row.kind != "sftp" {
                return Err(tr("Solo un servidor SFTP puede crear su índice desde aquí"));
            }
            let folder = parse_sftp_url(&row.url).map(|u| u.path).unwrap_or_else(|| "/".into());
            if !self.state.lock_().building.insert(id.to_string()) {
                return Ok(());
            }
            let ops = self.clone();
            let id = id.to_string();
            std::thread::spawn(move || {
                let result = ops.cache.fs(&id).map_err(|e| error_words(&e)).and_then(|fs| {
                    let cmd = index_command(&folder);
                    log::info!("net: building the server index of {id}: {cmd}");
                    fs.exec(&cmd, BUILD_TIMEOUT).map_err(|e| error_words(&e))
                });
                let (ok, message) = match result {
                    Ok((0, _)) => (true, tr("Índice creado en el servidor")),
                    Ok((_, out)) if out.contains(NOT_FOUND_MARK) => (false, tr("El servidor no tiene tunante instalado")),
                    Ok((code, out)) => {
                        let last = out.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string();
                        log::warn!("net: server index of {id} failed ({code}): {out}");
                        (false, tr("El índice no se pudo crear: {}").replace("{}", &last))
                    }
                    Err(e) => (false, e),
                };
                ops.state.lock_().building.remove(&id);
                if ok {
                    ops.refresh(&id);
                }
                let _ = ops.tx.send(OpsEvent::IndexBuilt { id, ok, message });
            });
            Ok(())
        }

        pub fn is_building_index(&self, id: &str) -> bool {
            self.state.lock_().building.contains(id)
        }

        /// The periodic part: reconnect backoff, probe-on-play, and a
        /// refresh per source at startup and then every `interval` (`None`:
        /// only at startup).
        pub fn tick(&self, interval: Option<Duration>) {
            self.cache.tick();
            self.probe_played();
            let now = Instant::now();
            let ids = self.cache.source_ids();
            let states: HashMap<String, ConnState> =
                ids.iter().map(|id| (id.clone(), self.cache.state(id))).collect();
            let due: Vec<String> = {
                let st = self.state.lock_();
                ids.into_iter()
                    .filter(|id| {
                        if st.running.contains_key(id) || st.removing.contains(id) {
                            return false;
                        }
                        let state = &states[id];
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

        /// Remove every held folder of a source after the user confirmed. On
        /// a worker with its own connection; [`OpsEvent::HeldRemoved`] reports.
        pub fn confirm_remove_held(&self, _db: &Database, id: &str) -> Result<(), String> {
            if self.is_refreshing(id) {
                return Err(tr("Espera a que termine la actualización"));
            }
            let dirs: Vec<String> = self.held_dirs(id).into_iter().map(|h| h.remote_dir).collect();
            if dirs.is_empty() {
                return Ok(());
            }
            let ops = self.clone();
            let id = id.to_string();
            std::thread::spawn(move || {
                let result = Database::new(&ops.dbfile)
                    .map_err(|e| e.to_string())
                    .and_then(|db| scan_remote::confirm_remove_dirs(&db, &id, &dirs));
                if result.is_ok() {
                    let mut st = ops.state.lock_();
                    st.held.remove(&id);
                    st.counts.remove(&id);
                }
                ops.cache.reload_index(&id);
                let _ = ops.tx.send(OpsEvent::HeldRemoved { id, result });
            });
            Ok(())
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

        /// Everything but pinned files and files in use, on a worker;
        /// [`OpsEvent::CacheCleared`] reports the bytes freed.
        pub fn clear_cache(&self) {
            let ops = self.clone();
            std::thread::spawn(move || {
                let freed = ops.cache.clear();
                log::info!("net: cache cleared, {freed} bytes freed");
                let _ = ops.tx.send(OpsEvent::CacheCleared { freed });
            });
        }

        /// On a worker; [`OpsEvent::CacheCleared`] reports the end.
        pub fn clear_source_cache(&self, id: &str) {
            let ops = self.clone();
            let id = id.to_string();
            std::thread::spawn(move || {
                let freed = ops.cache.clear_source(&id);
                let _ = ops.tx.send(OpsEvent::CacheCleared { freed });
            });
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

    /// Printed by [`index_command`] when no `tunante` is found on the server.
    const NOT_FOUND_MARK: &str = "TUNANTE_NOT_INSTALLED";

    /// The shell command that builds the index of `folder` (an SFTP URL's
    /// decoded path; `/~/x` is below the login folder): `tunante` on the
    /// PATH, then `~/.local/bin/tunante`, then `/usr/bin/tunante`.
    fn index_command(folder: &str) -> String {
        let quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
        let target = match folder.strip_prefix("/~") {
            Some("") | Some("/") => "\"$HOME\"".to_string(),
            Some(rest) if rest.starts_with('/') => format!("\"$HOME\"/{}", quote(rest.trim_start_matches('/'))),
            _ => quote(folder),
        };
        format!(
            "for t in tunante \"$HOME/.local/bin/tunante\" /usr/bin/tunante; do \
             if command -v \"$t\" >/dev/null 2>&1; then exec \"$t\" --index {target}; fi; done; \
             echo {NOT_FOUND_MARK}; exit 127"
        )
    }

    /// Connect, ping and list the root. Blocking.
    pub fn test_connection(form: &SourceForm) -> TestResult {
        let (cfg, secret) = match form_config(form) {
            Ok(v) => v,
            Err(message) => return TestResult { message, ..Default::default() },
        };
        let secret = secret.or_else(|| stored_secret(form, cfg.auth));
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
            Err(e) => failure(e, &cfg),
        }
    }

    /// A failed connection as the dialog shows it, trust fields included.
    fn failure(e: NetError, cfg: &SourceConfig) -> TestResult {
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

    /// The browser's one connection, kept while it is used with the same
    /// server and credentials.
    type Browser = (SourceConfig, Option<String>, Arc<dyn RemoteFs>);
    static BROWSER: Mutex<Option<Browser>> = Mutex::new(None);

    /// The child folders of `dir` ("/" is the server root) on the form's
    /// server, sorted case-insensitively. Blocking.
    pub fn browse(form: &SourceForm, dir: &str) -> Result<Vec<String>, String> {
        browse_full(form, &normalize_folder(dir)).map_err(|r| r.message)
    }

    /// [`browse`] with the trust fields of a failure, for the dialogs.
    pub fn browse_full(form: &SourceForm, dir: &str) -> Result<Vec<String>, TestResult> {
        let fail = |message: String| TestResult { message, ..Default::default() };
        let (cfg, secret) = server_config(form).map_err(fail)?;
        let secret = secret.or_else(|| stored_secret(form, cfg.auth));
        // Never held across the network: the UI thread takes it to close.
        let cached = match BROWSER.lock_().as_ref() {
            Some((c, s, fs)) if *c == cfg && *s == secret => Some(fs.clone()),
            _ => None,
        };
        let fs = match cached {
            Some(fs) => fs,
            None => {
                let fs: Arc<dyn RemoteFs> =
                    Arc::from(tunante_net::connect(&cfg, secret.as_deref()).map_err(|e| failure(e, &cfg))?);
                let old = BROWSER.lock_().replace((cfg.clone(), secret.clone(), fs.clone()));
                drop(old);
                fs
            }
        };
        match fs.list(normalize_folder(dir).trim_start_matches('/')) {
            Ok(entries) => {
                let mut names: Vec<String> =
                    entries.iter().filter(|e| e.is_dir).map(|e| e.name().to_string()).collect();
                names.sort_by_cached_key(|n| (n.to_lowercase(), n.clone()));
                names.dedup();
                Ok(names)
            }
            Err(e) => {
                // A broken connection is not reused; a missing folder keeps it.
                if !matches!(e, NetError::NotFound) {
                    let old = BROWSER.lock_().take();
                    drop(old);
                }
                Err(failure(e, &cfg))
            }
        }
    }

    /// Drop the browser's connection (the dialog closed). The connection
    /// itself is closed on a worker.
    pub fn close_browser() {
        if let Some(old) = BROWSER.lock_().take() {
            std::thread::spawn(move || drop(old));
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
        let mut url = form.url.trim().to_string();
        let folder = form.folder.trim();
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
                if !folder.is_empty() {
                    url = webdav_url(&url, folder);
                }
            }
            Kind::Sftp => {
                let parsed = parse_sftp_url(&url)
                    .ok_or_else(|| tr("La dirección tiene que ser sftp://servidor[:puerto]/carpeta"))?;
                if !folder.is_empty() {
                    url = sftp_url(&parsed.host, parsed.port, folder);
                }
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

    /// The form's server alone, at its root: what the browser connects to.
    fn server_config(form: &SourceForm) -> Result<(SourceConfig, Option<String>), String> {
        let root = SourceForm { folder: String::new(), ..form.clone() };
        let (mut cfg, secret) = form_config(&root)?;
        if cfg.kind == Kind::Sftp {
            if let Some(u) = parse_sftp_url(&cfg.url) {
                cfg.url = sftp_url(&u.host, u.port, "/");
            }
        }
        Ok((cfg, secret))
    }

    /// Editing with the secret left empty: the one the source has.
    fn stored_secret(form: &SourceForm, auth: Auth) -> Option<String> {
        (needs_secret(auth) && !form.source_id.is_empty())
            .then(|| secrets::load(&form.source_id))
            .flatten()
    }

    fn require_folder(form: &SourceForm) -> Result<(), String> {
        if form.folder.trim().is_empty() {
            return Err(tr("Elige la carpeta remota"));
        }
        Ok(())
    }

    /// WebDAV: the server part the user typed, to split the URL again on edit.
    fn server_url(form: &SourceForm, cfg: &SourceConfig) -> Option<String> {
        (cfg.kind == Kind::Webdav && !form.folder.trim().is_empty()).then(|| form.url.trim().to_string())
    }

    /// A stored source URL as the form's (server, folder). WebDAV without a
    /// remembered server part is all server, at its root.
    fn split_source_url(kind: &str, url: &str, server: Option<&str>) -> (String, String) {
        if kind == "sftp" {
            return match parse_sftp_url(url) {
                Some(u) => (sftp_url(&u.host, u.port, "/"), normalize_folder(&u.path)),
                None => (url.to_string(), "/".into()),
            };
        }
        match server.and_then(|s| webdav_folder(s, url).map(|f| (s.to_string(), f))) {
            Some(v) => v,
            None => (url.to_string(), "/".into()),
        }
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
        if s.index_unchanged {
            return tr("Índice del servidor sin cambios");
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
