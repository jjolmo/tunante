//! The network folders' screens: fills the `Net` global from [`NetUi`] and
//! wires its callbacks. The sidebar rows, the "Red" column, the scope strip,
//! the add/edit dialog, Ajustes › Red y caché and the phone's tree all read
//! from here.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use tunante_core::db::Database;
use tunante_core::i18n::tr;

use crate::netlink::{FileStatus, NetCache};
use crate::netui::{self, BrowseResult, NetUi, SourceForm, SourceView, StateKind, TestResult};
use crate::{AppWindow, ColumnChoice, Net, NetSource, PinnedRow, Scope, TableColumn, TableRow, TableState};

thread_local! {
    // Row builders that run outside the timer (refresh_pinned, rebuild_table,
    // the tree) read these instead of threading the controller through them.
    static NETUI: RefCell<Option<Rc<NetUi>>> = const { RefCell::new(None) };
    static SOURCES: RefCell<Vec<SourceView>> = const { RefCell::new(Vec::new()) };
    // (cached, pinned, cap) as of the last sync: a database sum, not for every tick.
    static USAGE: std::cell::Cell<(u64, u64, u64)> = const { std::cell::Cell::new((0, 0, 0)) };
}

fn with_netui<R>(f: impl FnOnce(&NetUi) -> R) -> Option<R> {
    NETUI.with(|n| n.borrow().as_deref().map(f))
}

fn source_for_root(path: &str) -> Option<SourceView> {
    SOURCES.with(|s| {
        s.borrow()
            .iter()
            .find(|v| Path::new(&v.mirror_root) == Path::new(path.trim_end_matches(['/', '\\'])))
            .cloned()
    })
}

fn source_by_id(id: &str) -> Option<SourceView> {
    SOURCES.with(|s| s.borrow().iter().find(|v| v.id == id).cloned())
}

/// Sidebar ids are `root:<id>`; a source's root row carries its own id.
fn source_id(id: &str) -> String {
    id.strip_prefix("root:").unwrap_or(id).to_string()
}

fn state_code(k: StateKind) -> i32 {
    match k {
        StateKind::Online => 1,
        StateKind::Busy => 2,
        StateKind::Offline => 3,
        StateKind::Error => 4,
    }
}

/// "webdav · nas.local/música/vgm"
fn source_sub(v: &SourceView) -> String {
    let url = v.url.split_once("://").map(|(_, r)| r).unwrap_or(&v.url);
    format!("{} · {}", v.kind, url.trim_end_matches('/'))
}

/// The word a row shows next to the source's name; "" when online (a dot).
fn short_state(v: &SourceView) -> String {
    match v.state_kind {
        StateKind::Online => String::new(),
        StateKind::Busy => v.state_text.clone(),
        StateKind::Offline => tr("sin conexión"),
        StateKind::Error => tr("error"),
    }
}

/// "4,1 GB", "612 MB": decimals with the comma the Spanish strings use.
fn human(bytes: u64) -> String {
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB).replace('.', ",")
    } else {
        format!("{} MB", (b / (1024.0 * 1024.0)).round() as u64)
    }
}

fn mmss(secs: u64) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// Before the first rows are built: the controller and the sources' states.
pub fn install(netui: Rc<NetUi>, db: &Database) {
    let sources = netui.list_sources(db);
    SOURCES.with(|s| *s.borrow_mut() = sources);
    NETUI.with(|n| *n.borrow_mut() = Some(netui));
}

// ------------------------------------------------------------------ rows

/// The sidebar's view of a folder row: (kind, state, state text).
pub fn pinned_state(path: &str) -> (i32, i32, String) {
    match source_for_root(path) {
        Some(v) => (1, state_code(v.state_kind), short_state(&v)),
        None => (0, 0, String::new()),
    }
}

/// The "Red" cell: (state code, text, dimmed).
pub fn cell(path: &str) -> (i32, SharedString, bool) {
    if !netui::is_remote(path) {
        return (0, SharedString::new(), false);
    }
    let status = with_netui(|n| n.file_status(path)).unwrap_or(FileStatus::Local);
    match status {
        FileStatus::Local => (0, SharedString::new(), false),
        FileStatus::Remote => (1, SharedString::new(), false),
        FileStatus::Queued => (2, tr("en cola").into(), false),
        FileStatus::Downloading(p) => (3, format!("{p} %").into(), false),
        FileStatus::Cached => (4, SharedString::new(), false),
        FileStatus::Pinned => (5, SharedString::new(), false),
        FileStatus::Unavailable => (6, SharedString::new(), true),
    }
}

/// A tree row's (kind, state, text): a source's root with its chip, or a
/// track inside one with its cache state.
pub fn library_state(path: &str, depth: usize, is_folder: bool) -> (i32, i32, String) {
    if !netui::is_remote(path) {
        return (0, 0, String::new());
    }
    if depth == 0 && is_folder {
        let v = with_netui(|n| n.source_of(path))
            .flatten()
            .and_then(|id| source_by_id(&id))
            .or_else(|| source_for_root(path));
        if let Some(v) = v {
            let text = match v.state_kind {
                StateKind::Online => tr("conectado"),
                _ => short_state(&v),
            };
            return (1, state_code(v.state_kind), text);
        }
    }
    if is_folder {
        if with_netui(|n| n.is_folder_pinned(path)).unwrap_or(false) {
            return (2, 5, tr("guardado"));
        }
        return (2, 0, String::new());
    }
    let (code, _, _) = cell(path);
    let text = match code {
        2 => tr("en cola"),
        3 => match with_netui(|n| n.file_status(path)) {
            Some(FileStatus::Downloading(p)) => tr("descargando {} %").replace("{}", &p.to_string()),
            _ => String::new(),
        },
        4 => tr("en caché"),
        5 => tr("guardado"),
        _ => String::new(),
    };
    (2, code, text)
}

/// After a cache change: repaint only the rows whose state moved.
pub fn update_table_rows(model: &VecModel<TableRow>) {
    for i in 0..model.row_count() {
        let Some(mut row) = model.row_data(i) else { continue };
        if row.net == 0 && !netui::is_remote(&row.path) {
            continue;
        }
        let (net, text, dim) = cell(&row.path);
        if net != row.net || text != row.net_text || dim != row.dim {
            row.net = net;
            row.net_text = text;
            row.dim = dim;
            model.set_row_data(i, row);
        }
    }
}

/// Same for the tree's rows inside a source.
pub fn update_library_rows(model: &VecModel<crate::LibraryRow>) {
    for i in 0..model.row_count() {
        let Some(mut row) = model.row_data(i) else { continue };
        if row.kind == 0 {
            continue;
        }
        let (kind, state, text) = library_state(&row.path, row.depth.max(0) as usize, row.is_folder);
        if kind != row.kind || state != row.state || text != row.state_text.as_str() {
            row.kind = kind;
            row.state = state;
            row.state_text = text.into();
            model.set_row_data(i, row);
        }
    }
}

// ------------------------------------------------------------------ Net global

/// Re-read the sources and the cache: the lists, the usage bar, the phone's
/// offline banner.
pub fn sync(ui: &AppWindow, db: &Database, netui: &NetUi) {
    let sources = netui.list_sources(db);
    let g = ui.global::<Net>();
    g.set_sources(ModelRc::new(VecModel::from(
        sources
            .iter()
            .map(|v| NetSource {
                id: v.id.clone().into(),
                name: v.name.clone().into(),
                sub: source_sub(v).into(),
                state: state_code(v.state_kind),
                state_text: v.state_text.clone().into(),
                count: v.track_count.to_string().into(),
            })
            .collect::<Vec<_>>(),
    )));

    let (cached, pinned, cap) = netui.usage();
    USAGE.with(|u| u.set((cached, pinned, cap)));
    g.set_usage_cached(human(cached.saturating_sub(pinned)).into());
    g.set_usage_pinned(human(pinned).into());
    let whole = if cap > 0 { cap } else { cached.max(1) };
    g.set_cached_frac((cached as f64 / whole as f64).min(1.0) as f32);
    g.set_pinned_frac((pinned as f64 / whole as f64).min(1.0) as f32);
    if cap > 0 {
        g.set_usage_free(
            tr("{} de {}")
                .replacen("{}", &human(cap.saturating_sub(cached)), 1)
                .replacen("{}", &human(cap), 1)
                .into(),
        );
        g.set_usage_line(
            tr("{} de {} · {} guardados sin conexión")
                .replacen("{}", &human(cached), 1)
                .replacen("{}", &human(cap), 1)
                .replacen("{}", &human(pinned), 1)
                .into(),
        );
    } else {
        g.set_usage_free(tr("sin límite").into());
        g.set_usage_line(
            tr("{} · {} guardados sin conexión")
                .replacen("{}", &human(cached), 1)
                .replacen("{}", &human(pinned), 1)
                .into(),
        );
    }

    SOURCES.with(|s| *s.borrow_mut() = sources);
}

/// The settings Ajustes shows, read once at startup.
pub fn push_settings(ui: &AppWindow, db: &Database, netui: &NetUi) {
    let g = ui.global::<Net>();
    g.set_available(netui.available());
    g.set_secrets_to_file(netui.secrets_go_to_file());
    g.set_cap_mb(crate::netsetup::cap_setting(db) as i32);
    g.set_prefetch(crate::netsetup::prefetch_setting(db) as i32);
    g.set_background(crate::netsetup::background_setting(db));
    g.set_refresh_min(crate::netsetup::refresh_minutes(db) as i32);
    let dir = netui.cache_dir().map(|d| tilde(&d)).unwrap_or_default();
    g.set_cache_dir(dir.into());
}

fn tilde(p: &Path) -> String {
    let s = p.to_string_lossy().to_string();
    match std::env::var("HOME") {
        Ok(h) if !h.is_empty() && s.starts_with(&h) => format!("~{}", &s[h.len()..]),
        _ => s,
    }
}

/// Every tick: the table's scope strip, the offline banners' countdowns, and
/// the transport's note. `scope` is the table's folder, when it has one.
pub fn tick_banners(ui: &AppWindow, netui: &NetUi, scope: Option<&str>) {
    let g = ui.global::<Net>();
    let scoped = scope
        .filter(|p| netui::is_remote(p))
        .and_then(|p| netui.source_of(p))
        .and_then(|id| source_by_id(&id));
    match scoped {
        Some(v) => {
            g.set_scope_id(v.id.clone().into());
            g.set_scope_name(v.name.clone().into());
            g.set_scope_sub(source_sub(&v).into());
            g.set_scope_state(state_code(v.state_kind));
            g.set_scope_state_text(v.state_text.clone().into());
            let (cached, _, cap) = USAGE.with(|u| u.get());
            let cache = if cap > 0 {
                tr("caché {} de {}").replacen("{}", &human(cached), 1).replacen("{}", &human(cap), 1)
            } else {
                tr("caché {}").replace("{}", &human(cached))
            };
            let n = netui.downloading();
            g.set_scope_traffic(
                if n > 0 {
                    format!("{} · {cache}", tr("{} descargando").replace("{}", &n.to_string()))
                } else {
                    cache
                }
                .into(),
            );
            g.set_scope_offline_text(
                tr("{} no responde ({}). Solo suena lo que está en la caché; el resto se salta.")
                    .replacen("{}", &v.name, 1)
                    .replacen("{}", &source_sub(&v), 1)
                    .into(),
            );
            g.set_scope_retry(
                netui
                    .retry_in(&v.id)
                    .map(|s| tr("siguiente intento en {}").replace("{}", &mmss(s)))
                    .unwrap_or_default()
                    .into(),
            );
            g.set_scope_held(v.held_text.clone().into());
            g.set_scope_index(v.index_text.clone().into());
            g.set_scope_can_build_index(v.can_build_index);
            g.set_scope_building_index(v.building_index);
        }
        None => {
            if !g.get_scope_id().is_empty() {
                g.set_scope_id(SharedString::new());
                g.set_scope_held(SharedString::new());
                g.set_scope_index(SharedString::new());
            }
        }
    }

    let offline = SOURCES.with(|s| s.borrow().iter().find(|v| v.state_kind == StateKind::Offline).cloned());
    match offline {
        Some(v) => {
            g.set_tree_offline_id(v.id.clone().into());
            g.set_tree_offline_text(
                tr("{} sin conexión. Solo suena lo guardado en el teléfono; lo demás se salta.")
                    .replace("{}", &v.name)
                    .into(),
            );
            g.set_tree_offline_retry(
                netui
                    .retry_in(&v.id)
                    .map(|s| tr("Siguiente intento en {}").replace("{}", &mmss(s)))
                    .unwrap_or_default()
                    .into(),
            );
        }
        None => {
            if !g.get_tree_offline_id().is_empty() {
                g.set_tree_offline_id(SharedString::new());
            }
        }
    }
}

/// "desde la caché" / "cargando… 40 %" under a remote track's title.
pub fn now_note(ui: &AppWindow, now_path: &str, loading: bool, progress: (u64, u64)) {
    let note = if now_path.is_empty() || !netui::is_remote(now_path) {
        String::new()
    } else if loading {
        match progress {
            (done, total) if total > 0 => {
                tr("cargando… {} %").replace("{}", &(done * 100 / total).min(99).to_string())
            }
            _ => tr("cargando…"),
        }
    } else {
        tr("desde la caché")
    };
    let g = ui.global::<Net>();
    if g.get_now_note() != note.as_str() {
        g.set_now_note(note.into());
    }
}

// ------------------------------------------------------------------ the form

/// What the dialog holds besides its fields: the accepted fingerprints, the
/// form the last test ran with, and the remote browser's place.
#[derive(Default)]
struct Dialog {
    host_key: String,
    tls_pin: String,
    tested: Option<SourceForm>,
    /// The folder the source had when the dialog opened ("" while adding).
    original_folder: String,
    /// The form and folder the browser last asked for.
    browse_form: Option<SourceForm>,
    browse_dir: String,
    /// Folders at the server root, once the browser has listed it.
    root_count: Option<usize>,
    /// The trust panel came from a browse: trusting reopens the browser.
    trust_from_browse: bool,
}

/// "/" or "/a/b"; "" stays "" (no folder chosen).
fn norm_folder(s: &str) -> String {
    let s = s.trim();
    if s.is_empty() {
        return String::new();
    }
    let segs: Vec<&str> = s.split('/').filter(|x| !x.is_empty() && *x != ".").collect();
    format!("/{}", segs.join("/"))
}

fn join_folder(dir: &str, name: &str) -> String {
    if dir == "/" { format!("/{name}") } else { format!("{dir}/{name}") }
}

fn parent_folder(dir: &str) -> String {
    match dir.rfind('/') {
        Some(0) | None => "/".into(),
        Some(i) => dir[..i].to_string(),
    }
}

fn form_from_ui(g: &Net, d: &Dialog) -> SourceForm {
    let user = g.get_user().trim().to_string();
    let password = g.get_password().to_string();
    let folder = norm_folder(&g.get_folder());
    let source_id = g.get_editing_id().to_string();
    if g.get_sftp() {
        let port = g.get_port().trim().to_string();
        let host = g.get_host().trim().to_string();
        let host = if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host };
        SourceForm {
            kind: "sftp".into(),
            name: g.get_name().trim().to_string(),
            url: format!("sftp://{host}:{}", if port.is_empty() { "22" } else { port.as_str() }),
            folder,
            source_id,
            username: user,
            password,
            remember: g.get_remember(),
            auth: match g.get_auth() {
                1 => "key",
                2 => "agent",
                _ => "password",
            }
            .into(),
            key_path: g.get_key_path().trim().to_string(),
            passphrase: g.get_passphrase().to_string(),
            host_key: d.host_key.clone(),
            ..Default::default()
        }
    } else {
        SourceForm {
            kind: "webdav".into(),
            name: g.get_name().trim().to_string(),
            url: g.get_url().trim().to_string(),
            folder,
            source_id,
            auth: if user.is_empty() && password.is_empty() { "none" } else { "password" }.into(),
            username: user,
            password,
            remember: g.get_remember(),
            tls_pin: d.tls_pin.clone(),
            allow_plain_http: g.get_allow_http(),
            ..Default::default()
        }
    }
}

fn form_to_ui(g: &Net, f: &SourceForm) {
    g.set_sftp(f.kind == "sftp");
    g.set_name(f.name.clone().into());
    g.set_user(f.username.clone().into());
    g.set_password(SharedString::new());
    g.set_passphrase(SharedString::new());
    g.set_remember(f.remember || f.kind.is_empty());
    g.set_key_path(f.key_path.clone().into());
    g.set_allow_http(f.allow_plain_http);
    g.set_auth(match f.auth.as_str() {
        "key" => 1,
        "agent" => 2,
        _ => 0,
    });
    g.set_folder(f.folder.clone().into());
    if f.kind == "sftp" {
        g.set_url(SharedString::new());
        // sftp://[user@]host[:port][/…]
        let rest = f.url.strip_prefix("sftp://").unwrap_or(&f.url);
        let hostport = rest.split('/').next().unwrap_or(rest);
        let hostport = hostport.rsplit('@').next().unwrap_or(hostport);
        let (host, port) = match hostport.rsplit_once(':') {
            Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty() => (h, p),
            _ => (hostport, "22"),
        };
        let host = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
        g.set_host(host.into());
        g.set_port(port.into());
    } else {
        g.set_url(f.url.clone().into());
        g.set_host(SharedString::new());
        g.set_port("22".into());
    }
}

/// The whole-server warning under the folder field: only for a folder that
/// is the server root and was not already the source's.
fn update_root_note(g: &Net, d: &Dialog) {
    let folder = norm_folder(&g.get_folder());
    let root = folder == "/" && !(g.get_editing_id() != "" && d.original_folder == "/");
    let note = if !root {
        String::new()
    } else if let Some(n) = d.root_count {
        tr("Vas a añadir el servidor entero: {} carpetas y todo lo que contienen. Se indexará todo.")
            .replace("{}", &n.to_string())
    } else {
        tr("Vas a añadir el servidor entero y todo lo que contiene. Se indexará todo.")
    };
    if note.is_empty() || g.get_root_note().is_empty() {
        g.set_root_confirmed(false);
    }
    g.set_root_note(note.into());
}

fn clear_test(g: &Net) {
    g.set_testing(false);
    g.set_tested_ok(false);
    g.set_test_failed(false);
    g.set_test_message(SharedString::new());
    g.set_trust_needed(false);
    g.set_dialog_error(SharedString::new());
}

/// A "Probar conexión" answer. Ignored when the form changed since it was asked.
pub fn apply_test(ui: &AppWindow, r: TestResult) {
    DIALOG.with(|d| {
        let d = d.borrow();
        let g = ui.global::<Net>();
        if !g.get_dialog_open() || d.tested.as_ref().map(connection) != Some(connection(&form_from_ui(&g, &d))) {
            g.set_testing(false);
            return;
        }
        g.set_testing(false);
        g.set_tested_ok(r.ok);
        g.set_test_failed(!r.ok);
        g.set_test_message(r.message.clone().into());
        let fp = r.host_key_fingerprint.clone().or(r.tls_fingerprint.clone());
        g.set_trust_needed(r.needs_trust && fp.is_some());
        if let Some(fp) = fp {
            let host = if g.get_sftp() { g.get_host().to_string() } else { url_host(&g.get_url()) };
            g.set_trust_fp(fp.into());
            g.set_trust_changed(r.changed);
            let (title, note) = match (g.get_sftp(), r.changed) {
                (true, false) => (
                    tr("Primera conexión con {}").replace("{}", &host),
                    tr("Comprueba que la huella coincide con la del servidor (ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub)."),
                ),
                (true, true) => (
                    tr("La clave de {} ha cambiado").replace("{}", &host),
                    tr("Si no la has cambiado tú, alguien puede estar haciéndose pasar por el servidor. Confía solo si sabes por qué ha cambiado."),
                ),
                (false, false) => (
                    tr("El certificado de {} no lo firma ninguna autoridad conocida").replace("{}", &host),
                    tr("Es normal en un NAS con certificado propio. Confía solo si coincide con el que muestra el panel del NAS."),
                ),
                (false, true) => (
                    tr("El certificado de {} ha cambiado").replace("{}", &host),
                    tr("Confía solo si sabes por qué ha cambiado: lo esperado es que siga siendo el mismo."),
                ),
            };
            g.set_trust_title(title.into());
            g.set_trust_note(note.into());
        }
    });
}

/// The fields a test depends on: the name, "Recordar" and the folder do not.
fn connection(f: &SourceForm) -> SourceForm {
    SourceForm { name: String::new(), remember: false, folder: String::new(), ..f.clone() }
}

fn url_host(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let host = rest.split('/').next().unwrap_or(rest);
    let host = host.rsplit('@').next().unwrap_or(host);
    host.split(':').next().unwrap_or(host).to_string()
}

thread_local! {
    static DIALOG: RefCell<Dialog> = RefCell::new(Dialog::default());
}

fn start_test(g: &Net, netui: &NetUi) {
    let form = DIALOG.with(|d| {
        let mut d = d.borrow_mut();
        let f = form_from_ui(g, &d);
        d.tested = Some(f.clone());
        d.trust_from_browse = false;
        f
    });
    clear_test(g);
    g.set_testing(true);
    netui.start_test(form);
}

fn crumbs(g: &Net, dir: &str) -> Vec<SharedString> {
    let root = if g.get_sftp() { g.get_host().trim().to_string() } else { url_host(&g.get_url()) };
    std::iter::once(if root.is_empty() { "/".to_string() } else { root })
        .chain(dir.split('/').filter(|s| !s.is_empty()).map(String::from))
        .map(SharedString::from)
        .collect()
}

/// Open (or move) the remote browser at `dir` and list it on a worker.
fn start_browse(g: &Net, netui: &NetUi, dir: &str) {
    let dir = norm_folder(dir);
    let dir = if dir.is_empty() { "/".to_string() } else { dir };
    let form = DIALOG.with(|d| {
        let mut d = d.borrow_mut();
        let f = form_from_ui(g, &d);
        d.browse_form = Some(f.clone());
        d.browse_dir = dir.clone();
        f
    });
    g.set_dialog_error(SharedString::new());
    g.set_browsing(true);
    g.set_browse_loading(true);
    g.set_browse_error(SharedString::new());
    g.set_browse_selected(-1);
    g.set_browse_path(dir.clone().into());
    g.set_browse_crumbs(ModelRc::new(VecModel::from(crumbs(g, &dir))));
    g.set_browse_folders(ModelRc::new(VecModel::<SharedString>::default()));
    netui.start_browse(form, dir);
}

/// A browser answer. Ignored when it is not for the folder or form on screen.
pub fn apply_browse(ui: &AppWindow, r: BrowseResult) {
    let g = ui.global::<Net>();
    let trust = DIALOG.with(|d| {
        let mut d = d.borrow_mut();
        let current = connection(&form_from_ui(&g, &d));
        let asked = d.browse_form.as_ref().map(connection);
        if !g.get_dialog_open() || !g.get_browsing() || r.dir != d.browse_dir || asked != Some(current) {
            return None;
        }
        g.set_browse_loading(false);
        match r.error {
            Some(e) if e.needs_trust => {
                // The trust panel lives in the form: show it there.
                g.set_browsing(false);
                d.tested = d.browse_form.clone();
                d.trust_from_browse = true;
                Some(e)
            }
            Some(e) => {
                g.set_browse_error(e.message.into());
                None
            }
            None => {
                if r.dir == "/" {
                    d.root_count = Some(r.folders.len());
                }
                // Listing the server vouches for the connection.
                d.tested = d.browse_form.clone();
                g.set_tested_ok(true);
                g.set_test_failed(false);
                g.set_trust_needed(false);
                g.set_browse_folders(ModelRc::new(VecModel::from(
                    r.folders.into_iter().map(SharedString::from).collect::<Vec<_>>(),
                )));
                None
            }
        }
    });
    if let Some(e) = trust {
        apply_test(ui, e);
        // apply_test keeps the browse origin for "Confiar".
        DIALOG.with(|d| d.borrow_mut().trust_from_browse = true);
    }
}

fn open_dialog(g: &Net, netui: &NetUi, db: &Database, id: Option<&str>) {
    let form = id.and_then(|id| netui.source_form(db, id));
    DIALOG.with(|d| {
        let mut d = d.borrow_mut();
        *d = Dialog::default();
        if let Some(f) = &form {
            d.host_key = f.host_key.clone();
            d.tls_pin = f.tls_pin.clone();
        }
    });
    clear_test(g);
    form_to_ui(g, &form.clone().unwrap_or_default());
    g.set_editing_id(id.filter(|_| form.is_some()).unwrap_or_default().into());
    g.set_browsing(false);
    g.set_browse_loading(false);
    DIALOG.with(|d| {
        let mut d = d.borrow_mut();
        d.original_folder = form.as_ref().map(|f| norm_folder(&f.folder)).unwrap_or_default();
        g.set_root_note(SharedString::new());
        update_root_note(g, &d);
    });
    g.set_dialog_open(true);
}

// ------------------------------------------------------------------ wiring

/// Everything of the app's the network callbacks reach.
pub struct Ctx {
    pub ui: slint::Weak<AppWindow>,
    pub db: Rc<Database>,
    pub netui: Rc<NetUi>,
    pub net: Option<NetCache>,
    pub player: Rc<RefCell<Option<crate::player::Player>>>,
    pub tree: Rc<RefCell<crate::library::Tree>>,
    pub views: crate::Views,
    pub table_state: Rc<RefCell<TableState>>,
    pub table_model: Rc<VecModel<TableRow>>,
    pub columns_model: Rc<VecModel<TableColumn>>,
    pub choices_model: Rc<VecModel<ColumnChoice>>,
    pub pinned_model: Rc<VecModel<PinnedRow>>,
    pub library_dirty: Arc<AtomicBool>,
}

impl Ctx {
    /// Sources came or went: new tree roots, sidebar, and a full re-read.
    fn sources_moved(&self, ui: &AppWindow) {
        let roots: Vec<PathBuf> = self
            .db
            .get_monitored_folders()
            .unwrap_or_default()
            .into_iter()
            .map(|f| PathBuf::from(f.path))
            .collect();
        let mode = self.tree.borrow().mode;
        let mut t = crate::library::Tree::new(roots);
        t.mode = mode;
        *self.tree.borrow_mut() = t;
        sync(ui, &self.db, &self.netui);
        crate::refresh_pinned(&self.db, &self.pinned_model);
        self.library_dirty.store(true, Ordering::Relaxed);
    }

    /// The first source shows the "Red" column, once: hiding it afterwards
    /// is the user's choice and sticks.
    fn show_net_column(&self, ui: &AppWindow) {
        if self.db.get_setting("net.column_added").ok().flatten().is_some() {
            return;
        }
        let _ = self.db.set_setting("net.column_added", "1");
        let mut st = self.table_state.borrow_mut();
        if !st.visible.iter().any(|k| k == "net") {
            st.visible.push("net".to_string());
            let _ = self.db.set_setting("mini.table_columns", &crate::persist_columns(&st));
            crate::rebuild_columns(ui, &st, &self.columns_model, &self.choices_model);
            crate::rebuild_table(&mut st, &self.table_model);
        }
    }

    fn repaint_rows(&self) {
        update_table_rows(&self.table_model);
        update_library_rows(&self.views.rows);
    }
}

pub fn wire(ui: &AppWindow, ctx: Rc<Ctx>) {
    push_settings(ui, &ctx.db, &ctx.netui);
    sync(ui, &ctx.db, &ctx.netui);
    let g = ui.global::<Net>();

    {
        let c = ctx.clone();
        g.on_open_add(move || {
            let Some(ui) = c.ui.upgrade() else { return };
            open_dialog(&ui.global::<Net>(), &c.netui, &c.db, None);
        });
    }
    {
        let c = ctx.clone();
        g.on_open_edit(move |id| {
            let Some(ui) = c.ui.upgrade() else { return };
            open_dialog(&ui.global::<Net>(), &c.netui, &c.db, Some(&source_id(&id)));
        });
    }
    {
        let c = ctx.clone();
        g.on_close_dialog(move || {
            let Some(ui) = c.ui.upgrade() else { return };
            let g = ui.global::<Net>();
            g.set_dialog_open(false);
            g.set_browsing(false);
            g.set_password(SharedString::new());
            g.set_passphrase(SharedString::new());
            c.netui.close_browser();
        });
    }
    {
        let c = ctx.clone();
        g.on_form_edited(move || {
            let Some(ui) = c.ui.upgrade() else { return };
            let g = ui.global::<Net>();
            if g.get_tested_ok() || g.get_test_message() != "" || g.get_trust_needed() {
                clear_test(&g);
            }
        });
    }
    {
        let c = ctx.clone();
        g.on_test(move || {
            let Some(ui) = c.ui.upgrade() else { return };
            start_test(&ui.global::<Net>(), &c.netui);
        });
    }
    {
        let c = ctx.clone();
        g.on_trust(move || {
            let Some(ui) = c.ui.upgrade() else { return };
            let g = ui.global::<Net>();
            let fp = g.get_trust_fp().to_string();
            let browse = DIALOG.with(|d| {
                let mut d = d.borrow_mut();
                if g.get_sftp() {
                    d.host_key = fp;
                } else {
                    d.tls_pin = fp;
                }
                d.trust_from_browse.then(|| d.browse_dir.clone())
            });
            match browse {
                Some(dir) => {
                    clear_test(&g);
                    start_browse(&g, &c.netui, &dir);
                }
                None => start_test(&g, &c.netui),
            }
        });
    }
    {
        let c = ctx.clone();
        g.on_distrust(move || {
            let Some(ui) = c.ui.upgrade() else { return };
            ui.global::<Net>().set_trust_needed(false);
        });
    }
    {
        // The key file: picked on a worker, collected by `tick`.
        let (tx, rx) = mpsc::channel::<String>();
        KEY_RX.with(|k| *k.borrow_mut() = Some(rx));
        g.on_pick_key(move || {
            let tx = tx.clone();
            std::thread::spawn(move || {
                if let Some(p) = crate::pick_files().into_iter().next() {
                    let _ = tx.send(p);
                }
            });
        });
    }
    {
        let c = ctx.clone();
        g.on_folder_edited(move || {
            let Some(ui) = c.ui.upgrade() else { return };
            let g = ui.global::<Net>();
            DIALOG.with(|d| update_root_note(&g, &d.borrow()));
        });
    }
    {
        let c = ctx.clone();
        g.on_browse(move || {
            let Some(ui) = c.ui.upgrade() else { return };
            let g = ui.global::<Net>();
            // Start where the field points, unless it is relative to the login folder.
            let folder = norm_folder(&g.get_folder());
            let dir = if folder.is_empty() || folder.contains('~') { "/".to_string() } else { folder };
            start_browse(&g, &c.netui, &dir);
        });
    }
    {
        let c = ctx.clone();
        g.on_browse_enter(move |i| {
            let Some(ui) = c.ui.upgrade() else { return };
            let g = ui.global::<Net>();
            let Some(name) = g.get_browse_folders().row_data(i.max(0) as usize) else { return };
            let dir = DIALOG.with(|d| d.borrow().browse_dir.clone());
            start_browse(&g, &c.netui, &join_folder(&dir, &name));
        });
    }
    {
        let c = ctx.clone();
        g.on_browse_crumb(move |i| {
            let Some(ui) = c.ui.upgrade() else { return };
            let g = ui.global::<Net>();
            let dir = DIALOG.with(|d| d.borrow().browse_dir.clone());
            let segs: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
            let n = (i.max(0) as usize).min(segs.len());
            start_browse(&g, &c.netui, &format!("/{}", segs[..n].join("/")));
        });
    }
    {
        let c = ctx.clone();
        g.on_browse_up(move || {
            let Some(ui) = c.ui.upgrade() else { return };
            let g = ui.global::<Net>();
            let dir = DIALOG.with(|d| d.borrow().browse_dir.clone());
            start_browse(&g, &c.netui, &parent_folder(&dir));
        });
    }
    {
        let c = ctx.clone();
        g.on_browse_retry(move || {
            let Some(ui) = c.ui.upgrade() else { return };
            let g = ui.global::<Net>();
            let dir = DIALOG.with(|d| d.borrow().browse_dir.clone());
            start_browse(&g, &c.netui, &dir);
        });
    }
    {
        let c = ctx.clone();
        g.on_browse_use(move || {
            let Some(ui) = c.ui.upgrade() else { return };
            let g = ui.global::<Net>();
            let dir = DIALOG.with(|d| d.borrow().browse_dir.clone());
            let sel = g.get_browse_selected();
            let folder = match (sel >= 0).then(|| g.get_browse_folders().row_data(sel as usize)).flatten() {
                Some(name) => join_folder(&dir, &name),
                None => dir,
            };
            g.set_folder(folder.into());
            g.set_browsing(false);
            DIALOG.with(|d| update_root_note(&g, &d.borrow()));
        });
    }
    {
        let c = ctx.clone();
        g.on_browse_close(move || {
            let Some(ui) = c.ui.upgrade() else { return };
            ui.global::<Net>().set_browsing(false);
        });
    }
    {
        let c = ctx.clone();
        g.on_save(move || {
            let Some(ui) = c.ui.upgrade() else { return };
            let g = ui.global::<Net>();
            let form = DIALOG.with(|d| form_from_ui(&g, &d.borrow()));
            let id = g.get_editing_id().to_string();
            let result = if id.is_empty() {
                c.netui.add_source(&c.db, &form)
            } else {
                c.netui.update_source(&c.db, &id, &form)
            };
            match result {
                Ok(_) => {
                    g.set_dialog_open(false);
                    g.set_browsing(false);
                    c.netui.close_browser();
                    g.set_password(SharedString::new());
                    g.set_passphrase(SharedString::new());
                    if id.is_empty() {
                        c.show_net_column(&ui);
                    }
                    c.sources_moved(&ui);
                    // Added from the first-run card: that card is done.
                    if ui.get_setup_mode() {
                        if ui.get_onboard_folders().row_count() > 0 {
                            ui.invoke_onboard_start();
                        } else {
                            ui.invoke_onboard_skip();
                        }
                    }
                }
                Err(e) => g.set_dialog_error(e.into()),
            }
        });
    }

    {
        let c = ctx.clone();
        g.on_refresh(move |id| c.netui.refresh_source(&source_id(&id)));
    }
    {
        let c = ctx.clone();
        g.on_retry(move |id| c.netui.retry(&source_id(&id)));
    }
    {
        let c = ctx.clone();
        g.on_keep_offline(move |id| {
            if let Some(v) = source_by_id(&source_id(&id)) {
                c.netui.pin_folder(&v.mirror_root);
            }
        });
    }
    {
        let c = ctx.clone();
        g.on_clear_source(move |id| {
            c.netui.clear_source_cache(&source_id(&id));
            c.repaint_rows();
        });
    }
    {
        let c = ctx.clone();
        g.on_remove(move |id| {
            let Some(ui) = c.ui.upgrade() else { return };
            let id = source_id(&id);
            if let Some(v) = source_by_id(&id) {
                // The table narrowed to the source would point at nothing.
                let mut st = c.table_state.borrow_mut();
                if matches!(&st.scope, Scope::Folder(p) | Scope::Tree(p) if p.starts_with(&v.mirror_root)) {
                    st.scope = Scope::Library;
                    ui.set_table_folder_id(SharedString::new());
                    ui.set_table_scope_label(SharedString::new());
                }
            }
            match c.netui.remove_source(&c.db, &id) {
                Ok(()) => c.sources_moved(&ui),
                Err(e) => ui.set_error_toast(e.into()),
            }
        });
    }
    {
        let c = ctx.clone();
        g.on_build_index(move |id| {
            let Some(ui) = c.ui.upgrade() else { return };
            match c.netui.build_server_index(&c.db, &source_id(&id)) {
                Ok(()) => sync(&ui, &c.db, &c.netui),
                Err(e) => {
                    ui.set_error_toast(e.into());
                    ui.set_error_toast_age(0);
                }
            }
        });
    }
    {
        let c = ctx.clone();
        g.on_confirm_held(move |id| {
            let Some(ui) = c.ui.upgrade() else { return };
            // The rows go on a worker; `tick` resyncs when it is done.
            if let Err(e) = c.netui.confirm_remove_held(&c.db, &source_id(&id)) {
                ui.set_error_toast(e.into());
            }
        });
    }

    {
        let c = ctx.clone();
        g.on_pin_track(move |p| {
            c.netui.pin_track(&p);
            c.repaint_rows();
        });
    }
    {
        let c = ctx.clone();
        g.on_unpin_track(move |p| {
            c.netui.unpin_track(&p);
            c.repaint_rows();
        });
    }
    {
        let c = ctx.clone();
        g.on_pin_folder(move |p| {
            c.netui.pin_folder(&p);
            c.repaint_rows();
        });
    }
    {
        let c = ctx.clone();
        g.on_unpin_folder(move |p| {
            c.netui.unpin_folder(&p);
            c.repaint_rows();
        });
    }
    {
        let c = ctx.clone();
        g.on_fetch_folder(move |p| {
            // A track's path names its folder; a folder's path is itself.
            let base = tunante_core::vgm_path::parse_vgm_path(&p).0.to_string();
            let dir = if Path::new(&base).is_dir() {
                base
            } else {
                Path::new(&base).parent().map(|d| d.to_string_lossy().to_string()).unwrap_or(base)
            };
            c.netui.fetch_folder(&dir);
            c.repaint_rows();
        });
    }

    {
        let c = ctx.clone();
        g.on_set_cap(move |k| {
            let Some(ui) = c.ui.upgrade() else { return };
            let mb: u64 = k.parse().unwrap_or(crate::netsetup::DEFAULT_CAP_MB);
            netui::set_cap_mb(&c.db, c.net.as_ref(), mb);
            ui.global::<Net>().set_cap_mb(mb as i32);
            sync(&ui, &c.db, &c.netui);
        });
    }
    {
        let c = ctx.clone();
        g.on_set_prefetch(move |k| {
            let Some(ui) = c.ui.upgrade() else { return };
            let n: usize = k.parse::<usize>().unwrap_or(3).min(10);
            netui::set_prefetch(&c.db, n);
            if let Some(p) = c.player.borrow_mut().as_mut() {
                p.set_prefetch(n);
            }
            ui.global::<Net>().set_prefetch(n as i32);
        });
    }
    {
        let c = ctx.clone();
        g.on_toggle_background(move || {
            let Some(ui) = c.ui.upgrade() else { return };
            let g = ui.global::<Net>();
            let on = !g.get_background();
            netui::set_background(&c.db, c.net.as_ref(), on);
            g.set_background(on);
        });
    }
    {
        let c = ctx.clone();
        g.on_set_refresh(move |k| {
            let Some(ui) = c.ui.upgrade() else { return };
            let m: u64 = k.parse().unwrap_or(60);
            netui::set_refresh_min(&c.db, m);
            ui.global::<Net>().set_refresh_min(m as i32);
        });
    }
    {
        let c = ctx.clone();
        g.on_clear_cache(move || {
            let Some(ui) = c.ui.upgrade() else { return };
            ui.global::<Net>().set_cache_cleared_text(tr("Vaciando…").into());
            c.netui.clear_cache();
            sync(&ui, &c.db, &c.netui);
            c.repaint_rows();
        });
    }
    {
        let c = ctx.clone();
        g.on_open_cache_dir(move || {
            if let Some(d) = c.netui.cache_dir() {
                crate::integrate::reveal(&d);
            }
        });
    }
}

thread_local! {
    static KEY_RX: RefCell<Option<mpsc::Receiver<String>>> = const { RefCell::new(None) };
}

/// From the 500 ms timer, after [`NetUi::tick`].
pub fn tick(ui: &AppWindow, ctx: &Ctx, t: &netui::NetTick, scope: Option<&str>) {
    if let Some(r) = &t.test {
        apply_test(ui, r.clone());
    }
    for r in &t.browse {
        apply_browse(ui, r.clone());
    }
    for (id, error) in &t.removed {
        match error {
            Some(e) => {
                ui.set_error_toast(e.clone().into());
                ui.set_error_toast_age(0);
            }
            None => log::info!("red: {id} quitada"),
        }
        ctx.sources_moved(ui);
    }
    if let Some(freed) = t.cache_cleared {
        ui.global::<Net>().set_cache_cleared_text(tr("Caché vaciada: {} liberados").replace("{}", &human(freed)).into());
    }
    for (id, ok, message) in &t.index_built {
        let name = source_by_id(id).map(|v| v.name).unwrap_or_default();
        if *ok {
            log::info!("red: {id}: {message}");
        } else {
            ui.set_error_toast(format!("{name}: {message}").into());
            ui.set_error_toast_age(0);
        }
    }
    for (_, result) in &t.held_removed {
        match result {
            Ok(_) => ctx.library_dirty.store(true, Ordering::Relaxed),
            Err(e) => {
                ui.set_error_toast(e.clone().into());
                ui.set_error_toast_age(0);
            }
        }
    }
    KEY_RX.with(|k| {
        if let Some(rx) = k.borrow().as_ref() {
            while let Ok(p) = rx.try_recv() {
                let g = ui.global::<Net>();
                g.set_key_path(p.into());
                g.invoke_form_edited();
            }
        }
    });
    if t.sources_changed {
        sync(ui, &ctx.db, &ctx.netui);
        ctx.repaint_rows();
    } else if t.states_changed {
        sync(ui, &ctx.db, &ctx.netui);
    }
    // A failed refresh says why, unless the offline banner already does.
    for (id, ok, message) in &t.indexed {
        let Some(v) = source_by_id(id).filter(|v| !ok && v.state_kind != StateKind::Offline) else { continue };
        ui.set_error_toast(format!("{}: {message}", v.name).into());
        ui.set_error_toast_age(0);
    }
    tick_banners(ui, &ctx.netui, scope);
}
