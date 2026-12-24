//! The local mirror and everything that fills and empties it.
//!
//! `NetCache` owns one connection per source, a priority queue of "file set"
//! jobs (a track plus the companions its format needs), the playback tickets
//! the player waits on, leases that protect files a core may reopen, the
//! prefetch window, eviction down to the size cap, and derived pins.
//! See `docs/network-folder-plan.md` §2.6, §2.7, §2.10 and §4.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tunante_core::db::net::{NetFileRow, NetSourceRow};
use tunante_core::db::Database;
use tunante_core::vgm_path;

use crate::backend::{parent, RemoteFs, Validator};
use crate::companions::{self, Family, Listing};
use crate::source::{Auth, Kind, SourceConfig};
use crate::{secrets, NetError};

/// Transfers at once per source.
const PER_SOURCE: usize = 2;
const WORKERS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Priority {
    Now = 0,
    Next = 1,
    Index = 2,
    Offline = 3,
}

/// A source's connection state, as the UI shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnState {
    Unknown,
    Connecting,
    Online,
    Indexing {
        done: u32,
        total: u32,
    },
    /// Unreachable; retried with backoff.
    Offline(String),
    /// Needs the user (auth, host key, certificate). Not retried.
    Error(NetError),
}

impl ConnState {
    pub fn is_usable(&self) -> bool {
        matches!(
            self,
            ConnState::Unknown
                | ConnState::Connecting
                | ConnState::Online
                | ConnState::Indexing { .. }
        )
    }
}

/// What the cache knows about one file, for the track table's "Red" column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileStatus {
    /// Not a mirror path.
    Local,
    /// On the server; downloads when played.
    Remote,
    Queued,
    Downloading(u8),
    Cached,
    Pinned,
    /// Source unreachable and not cached.
    Unavailable,
}

pub enum Prepared {
    Local,
    Ready(Lease),
    Pending(u64),
    Unavailable(String),
}

pub enum TicketStatus {
    Pending { done: u64, total: u64 },
    Ready(Lease),
    Failed(String),
}

/// Protects a set of mirror files from eviction and from being replaced in
/// place while a core may reopen them. Released on drop.
#[derive(Clone)]
pub struct Lease(Arc<LeaseInner>);

struct LeaseInner {
    cache: Arc<Inner>,
    paths: Vec<String>,
}

impl Drop for LeaseInner {
    fn drop(&mut self) {
        let mut leases = self.cache.leases.lock();
        for p in &self.paths {
            if let Some(n) = leases.get_mut(p) {
                *n -= 1;
                if *n == 0 {
                    leases.remove(p);
                }
            }
        }
        drop(leases);
        apply_deferred(&self.cache);
    }
}

impl Lease {
    pub fn paths(&self) -> &[String] {
        &self.0.paths
    }
}

/// The listing of one source, in memory, with the companion rules' view.
#[derive(Default)]
struct SourceIndex {
    /// remote path → row
    files: HashMap<String, NetFileRow>,
    /// mirror path → remote path
    by_path: HashMap<String, String>,
    /// remote dir → file names in it
    dirs: HashMap<String, Vec<String>>,
    sizes: HashMap<String, u64>,
}

impl SourceIndex {
    fn build(rows: Vec<NetFileRow>) -> Self {
        let mut idx = SourceIndex::default();
        for r in rows {
            let Some(remote) = r.remote_path.clone() else {
                continue;
            };
            let dir = parent(&remote).to_string();
            let name = remote.rsplit('/').next().unwrap_or(&remote).to_string();
            idx.dirs.entry(dir.clone()).or_default().push(name);
            *idx.sizes.entry(dir).or_default() += r.size.max(0) as u64;
            idx.by_path.insert(r.path.clone(), remote.clone());
            idx.files.insert(remote, r);
        }
        idx
    }
}

impl Listing for SourceIndex {
    fn exists(&self, rel: &str) -> bool {
        self.files.contains_key(rel)
    }
    fn files_in(&self, dir: &str) -> Vec<String> {
        self.dirs.get(dir).cloned().unwrap_or_default()
    }
    fn dir_total_size(&self, dir: &str) -> u64 {
        self.sizes.get(dir).copied().unwrap_or(0)
    }
}

struct Source {
    row: NetSourceRow,
    fs: Option<Arc<dyn RemoteFs>>,
    state: ConnState,
    retry_at: Option<Instant>,
    backoff: u32,
    index: Arc<SourceIndex>,
    active: usize,
}

struct Job {
    seq: u64,
    prio: Priority,
    source: String,
    /// Remote path of the track (or file) whose set to fetch.
    remote: String,
    ticket: Option<u64>,
    cancel: Arc<AtomicBool>,
}

enum TicketState {
    Pending,
    Ready(Vec<String>),
    Failed(String),
}

struct Deferred {
    staging: PathBuf,
    target: PathBuf,
    path: String,
    size: i64,
    etag: Option<String>,
    mtime: Option<i64>,
}

struct Inner {
    root: PathBuf,
    db: Mutex<Database>,
    sources: Mutex<HashMap<String, Source>>,
    jobs: Mutex<Vec<Job>>,
    running: Mutex<Vec<(u64, Priority, String, Arc<AtomicBool>)>>,
    cv: Condvar,
    cv_lock: std::sync::Mutex<()>,
    seq: AtomicU64,
    leases: Mutex<HashMap<String, usize>>,
    window: Mutex<Vec<String>>,
    sets: Mutex<HashMap<String, Vec<String>>>,
    tickets: Mutex<HashMap<u64, TicketState>>,
    progress: Mutex<HashMap<String, (u64, u64)>>,
    deferred: Mutex<Vec<Deferred>>,
    cap: AtomicU64,
    metered: AtomicBool,
    background: AtomicBool,
    dirty: AtomicBool,
    art_dirty: AtomicBool,
    /// Cache state changed since the index was built: mirror path → the
    /// cached copy's (size, etag, mtime), or None once evicted. Updated in
    /// place, so a finished download never clones a whole source's index.
    overlay: Mutex<HashMap<String, Option<(i64, Option<String>, Option<i64>)>>>,
    /// Track paths whose whole file set finished downloading (played or
    /// pinned), for the probe-on-play pass. Drained by `take_materialized`.
    materialized: Mutex<Vec<String>>,
    /// Track files the server refused (gone, or not the size the listing
    /// says): unavailable until the next refresh reloads the source.
    missing: Mutex<HashSet<String>>,
}

/// Cheap to clone; every clone is the same cache.
#[derive(Clone)]
pub struct NetCache {
    inner: Arc<Inner>,
}

fn now_secs() -> i64 {
    tunante_core::db::net::now_secs()
}

fn base_of(path: &str) -> &str {
    vgm_path::parse_vgm_path(path).0
}

impl NetCache {
    /// Open the cache. `db_path` is the library database; `root` the mirror
    /// directory (`<data>/net`). Starts the workers and the startup
    /// reconciliation.
    pub fn start(db_path: &Path, root: PathBuf) -> Result<NetCache, String> {
        std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
        let db = Database::new(db_path).map_err(|e| e.to_string())?;
        let inner = Arc::new(Inner {
            root,
            db: Mutex::new(db),
            sources: Mutex::new(HashMap::new()),
            jobs: Mutex::new(Vec::new()),
            running: Mutex::new(Vec::new()),
            cv: Condvar::new(),
            cv_lock: std::sync::Mutex::new(()),
            seq: AtomicU64::new(1),
            leases: Mutex::new(HashMap::new()),
            window: Mutex::new(Vec::new()),
            sets: Mutex::new(HashMap::new()),
            tickets: Mutex::new(HashMap::new()),
            progress: Mutex::new(HashMap::new()),
            deferred: Mutex::new(Vec::new()),
            cap: AtomicU64::new(5 * 1024 * 1024 * 1024),
            metered: AtomicBool::new(false),
            background: AtomicBool::new(true),
            dirty: AtomicBool::new(true),
            art_dirty: AtomicBool::new(false),
            overlay: Mutex::new(HashMap::new()),
            materialized: Mutex::new(Vec::new()),
            missing: Mutex::new(HashSet::new()),
        });
        let cache = NetCache { inner };
        cache.reload_sources();
        for i in 0..WORKERS {
            let c = cache.clone();
            std::thread::Builder::new()
                .name(format!("net-worker-{i}"))
                .spawn(move || c.worker())
                .map_err(|e| e.to_string())?;
        }
        let c = cache.clone();
        std::thread::Builder::new()
            .name("net-reconcile".into())
            .spawn(move || c.reconcile())
            .map_err(|e| e.to_string())?;
        Ok(cache)
    }

    pub fn root(&self) -> &Path {
        &self.inner.root
    }

    /// The mirror root of a new source.
    pub fn mirror_root_for(&self, source_id: &str) -> PathBuf {
        self.inner.root.join(source_id)
    }

    // ---------------------------------------------------------------- sources

    /// Re-read `net_sources` (after adding, editing or removing one).
    pub fn reload_sources(&self) {
        let rows = self.inner.db.lock().net_sources().unwrap_or_default();
        let mut sources = self.inner.sources.lock();
        let ids: HashSet<String> = rows.iter().map(|r| r.id.clone()).collect();
        sources.retain(|id, _| ids.contains(id));
        for row in rows {
            let files = self.inner.db.lock().net_files(&row.id).unwrap_or_default();
            match sources.get_mut(&row.id) {
                Some(s) => {
                    if s.row != row {
                        s.fs = None;
                        s.state = ConnState::Unknown;
                        s.retry_at = None;
                    }
                    s.row = row;
                    s.index = Arc::new(SourceIndex::build(files));
                }
                None => {
                    sources.insert(
                        row.id.clone(),
                        Source {
                            row,
                            fs: None,
                            state: ConnState::Unknown,
                            retry_at: None,
                            backoff: 0,
                            index: Arc::new(SourceIndex::build(files)),
                            active: 0,
                        },
                    );
                }
            }
        }
        self.inner.dirty.store(true, Ordering::Relaxed);
    }

    /// Re-read one source's listing after the indexer changed it.
    pub fn reload_index(&self, source_id: &str) {
        let files = self
            .inner
            .db
            .lock()
            .net_files(source_id)
            .unwrap_or_default();
        if let Some(s) = self.inner.sources.lock().get_mut(source_id) {
            s.index = Arc::new(SourceIndex::build(files));
        }
        let root = self.inner.root.join(source_id).to_string_lossy().to_string();
        self.inner.overlay.lock().retain(|p, _| !p.starts_with(&root));
        self.inner.missing.lock().retain(|p| !p.starts_with(&root));
        self.inner.sets.lock().clear();
        self.inner.dirty.store(true, Ordering::Relaxed);
    }

    pub fn source_ids(&self) -> Vec<String> {
        self.inner.sources.lock().keys().cloned().collect()
    }

    pub fn states(&self) -> Vec<(String, ConnState)> {
        self.inner
            .sources
            .lock()
            .iter()
            .map(|(k, v)| (k.clone(), v.state.clone()))
            .collect()
    }

    pub fn state(&self, source_id: &str) -> ConnState {
        self.inner
            .sources
            .lock()
            .get(source_id)
            .map(|s| s.state.clone())
            .unwrap_or(ConnState::Unknown)
    }

    pub fn set_indexing(&self, source_id: &str, done: u32, total: u32) {
        if let Some(s) = self.inner.sources.lock().get_mut(source_id) {
            if s.state.is_usable() {
                s.state = ConnState::Indexing { done, total };
            }
        }
        self.inner.dirty.store(true, Ordering::Relaxed);
    }

    pub fn clear_indexing(&self, source_id: &str) {
        if let Some(s) = self.inner.sources.lock().get_mut(source_id) {
            if matches!(s.state, ConnState::Indexing { .. }) {
                s.state = ConnState::Online;
            }
        }
        self.inner.dirty.store(true, Ordering::Relaxed);
    }

    /// Retry an offline source now (the "Reintentar" button, or a press on
    /// one of its tracks).
    pub fn retry(&self, source_id: &str) {
        if let Some(s) = self.inner.sources.lock().get_mut(source_id) {
            if matches!(s.state, ConnState::Offline(_)) {
                s.retry_at = None;
                s.state = ConnState::Unknown;
            }
        }
        self.kick();
    }

    /// Forget a source's connection and error after it was edited: a new
    /// password leaves the row unchanged, so `reload_sources` alone would keep
    /// the old auth error.
    pub fn reset(&self, source_id: &str) {
        if let Some(s) = self.inner.sources.lock().get_mut(source_id) {
            s.fs = None;
            s.state = ConnState::Unknown;
            s.retry_at = None;
            s.backoff = 0;
        }
        self.inner.dirty.store(true, Ordering::Relaxed);
        self.kick();
    }

    /// The source a mirror path belongs to.
    pub fn source_of(&self, path: &str) -> Option<String> {
        let rel = Path::new(base_of(path))
            .strip_prefix(&self.inner.root)
            .ok()?;
        let id = rel
            .components()
            .next()?
            .as_os_str()
            .to_string_lossy()
            .to_string();
        self.inner.sources.lock().contains_key(&id).then_some(id)
    }

    /// How to reach a source, minus its secret.
    pub fn config_of(row: &NetSourceRow) -> SourceConfig {
        SourceConfig {
            kind: Kind::parse(&row.kind).unwrap_or(Kind::Webdav),
            url: row.url.clone(),
            username: row.username.clone(),
            auth: Auth::parse(&row.auth),
            key_path: row.key_path.clone(),
            host_key: row.host_key.clone(),
            tls_pin: row.tls_pin.clone(),
            allow_plain_http: row.allow_plain_http,
        }
    }

    /// A connected backend for a source, connecting if needed.
    pub fn fs(&self, source_id: &str) -> Result<Arc<dyn RemoteFs>, NetError> {
        let row = {
            let mut sources = self.inner.sources.lock();
            let s = sources.get_mut(source_id).ok_or(NetError::NotFound)?;
            if let Some(fs) = &s.fs {
                return Ok(fs.clone());
            }
            match &s.state {
                ConnState::Error(e) => return Err(e.clone()),
                ConnState::Offline(m)
                    if s.retry_at.map(|t| Instant::now() < t).unwrap_or(false) =>
                {
                    return Err(NetError::Offline(m.clone()))
                }
                _ => {}
            }
            s.state = ConnState::Connecting;
            s.row.clone()
        };
        self.inner.dirty.store(true, Ordering::Relaxed);
        let secret = secrets::load(&row.id);
        let result = crate::source::connect(&Self::config_of(&row), secret.as_deref());
        let mut sources = self.inner.sources.lock();
        let Some(s) = sources.get_mut(source_id) else {
            return Err(NetError::NotFound);
        };
        match result {
            Ok(fs) => {
                let fs: Arc<dyn RemoteFs> = Arc::from(fs);
                s.fs = Some(fs.clone());
                s.state = ConnState::Online;
                s.backoff = 0;
                s.retry_at = None;
                drop(sources);
                let _ = self
                    .inner
                    .db
                    .lock()
                    .set_net_source_status(source_id, true, None);
                self.inner.dirty.store(true, Ordering::Relaxed);
                Ok(fs)
            }
            Err(e) => {
                Self::mark_failed(s, &e);
                drop(sources);
                let _ = self.inner.db.lock().set_net_source_status(
                    source_id,
                    false,
                    Some(&e.to_string()),
                );
                self.inner.dirty.store(true, Ordering::Relaxed);
                Err(e)
            }
        }
    }

    fn mark_failed(s: &mut Source, e: &NetError) {
        s.fs = None;
        if e.is_transient() {
            const STEPS: [u64; 5] = [30, 60, 120, 300, 600];
            let wait = STEPS[(s.backoff as usize).min(STEPS.len() - 1)];
            s.backoff += 1;
            s.retry_at = Some(Instant::now() + Duration::from_secs(wait));
            s.state = ConnState::Offline(e.to_string());
        } else {
            s.state = ConnState::Error(e.clone());
        }
    }

    /// A transfer failed. One file's error says nothing about the source:
    /// an `Io` (a 500, a permission problem) is that file's; an `Offline`
    /// mid-read (a timeout) drops the connection so the next call reconnects,
    /// and only a failed reconnect (in `fs`) marks the source offline.
    fn report_error(&self, source_id: &str, e: &NetError) {
        match e {
            NetError::Cancelled | NetError::Changed | NetError::NotFound | NetError::Io(_) => return,
            NetError::Offline(_) => {
                if let Some(s) = self.inner.sources.lock().get_mut(source_id) {
                    s.fs = None;
                }
            }
            _ => {
                if let Some(s) = self.inner.sources.lock().get_mut(source_id) {
                    Self::mark_failed(s, e);
                }
            }
        }
        self.inner.dirty.store(true, Ordering::Relaxed);
    }

    /// Seconds until an offline source's next retry, for the UI.
    pub fn retry_in(&self, source_id: &str) -> Option<u64> {
        let s = self.inner.sources.lock();
        let t = s.get(source_id)?.retry_at?;
        Some(t.saturating_duration_since(Instant::now()).as_secs())
    }

    /// Called from the UI timer: reconnects sources whose backoff ran out.
    pub fn tick(&self) {
        let due: Vec<String> = self
            .inner
            .sources
            .lock()
            .iter()
            .filter(|(_, s)| {
                matches!(s.state, ConnState::Offline(_))
                    && s.retry_at.map(|t| Instant::now() >= t).unwrap_or(true)
            })
            .map(|(k, _)| k.clone())
            .collect();
        for id in due {
            let c = self.clone();
            std::thread::spawn(move || {
                let _ = c.fs(&id);
                c.kick();
            });
        }
    }

    // ---------------------------------------------------------------- settings

    pub fn set_cap_bytes(&self, cap: u64) {
        self.inner.cap.store(cap, Ordering::Relaxed);
        let c = self.clone();
        std::thread::spawn(move || c.evict(false));
    }

    pub fn cap_bytes(&self) -> u64 {
        self.inner.cap.load(Ordering::Relaxed)
    }

    /// On a metered network only what the user presses downloads.
    pub fn set_metered(&self, metered: bool) {
        self.inner.metered.store(metered, Ordering::Relaxed);
        self.kick();
    }

    /// Whether downloads nobody waits on (prefetch, pins) may run.
    pub fn set_background_allowed(&self, allowed: bool) {
        self.inner.background.store(allowed, Ordering::Relaxed);
        self.kick();
    }

    /// (cached bytes, of which pinned).
    pub fn usage(&self) -> (u64, u64) {
        let (a, b) = self.inner.db.lock().net_cache_usage().unwrap_or((0, 0));
        (a.max(0) as u64, b.max(0) as u64)
    }

    /// Whether anything the UI shows changed since the last call.
    pub fn take_dirty(&self) -> bool {
        self.inner.dirty.swap(false, Ordering::Relaxed)
    }

    // ---------------------------------------------------------------- status

    pub fn is_mirror_path(&self, path: &str) -> bool {
        Path::new(base_of(path)).starts_with(&self.inner.root)
    }

    pub fn file_status(&self, path: &str) -> FileStatus {
        let base = base_of(path);
        let Some(src) = self.source_of(base) else {
            return FileStatus::Local;
        };
        if let Some((done, total)) = self.inner.progress.lock().get(base) {
            let pct = if *total > 0 {
                (*done * 100 / *total).min(99) as u8
            } else {
                0
            };
            return FileStatus::Downloading(pct);
        }
        let (row, usable) = {
            let sources = self.inner.sources.lock();
            let Some(s) = sources.get(&src) else {
                return FileStatus::Local;
            };
            let row = s
                .index
                .by_path
                .get(base)
                .and_then(|r| s.index.files.get(r))
                .cloned();
            (row, s.state.is_usable())
        };
        let Some(row) = row else {
            return FileStatus::Remote;
        };
        if self.inner.missing.lock().contains(base) {
            return FileStatus::Unavailable;
        }
        if self.is_cached(&row) {
            return if row.pinned {
                FileStatus::Pinned
            } else {
                FileStatus::Cached
            };
        }
        let queued =
            self.inner.jobs.lock().iter().any(|j| {
                j.source == src && j.remote == row.remote_path.clone().unwrap_or_default()
            });
        if queued {
            return FileStatus::Queued;
        }
        if usable {
            FileStatus::Remote
        } else {
            FileStatus::Unavailable
        }
    }

    /// Number of files downloading right now, for the status strip.
    pub fn downloading(&self) -> usize {
        self.inner.progress.lock().len()
    }

    // ---------------------------------------------------------------- sets

    fn index_of(&self, src: &str) -> Option<Arc<SourceIndex>> {
        self.inner.sources.lock().get(src).map(|s| s.index.clone())
    }

    fn mirror_path(idx: &SourceIndex, remote: &str) -> Option<String> {
        idx.files.get(remote).map(|r| r.path.clone())
    }

    /// The remote paths of a track's set that can be known from the listing
    /// and the dependencies recorded so far, plus content companions of the
    /// members already on disk.
    fn known_set(&self, idx: &SourceIndex, remote: &str) -> Vec<String> {
        let mut set: Vec<String> = vec![remote.to_string()];
        let st = companions::static_companions(remote, idx);
        set.extend(st.files);
        if let Some(dir) = st.whole_dir {
            for name in idx.files_in(&dir) {
                set.push(crate::backend::join(&dir, &name));
            }
        }
        if let Some(path) = Self::mirror_path(idx, remote) {
            if let Ok(deps) = self.inner.db.lock().net_deps(&path) {
                for d in deps {
                    if let Some(r) = idx.by_path.get(&d) {
                        set.push(r.clone());
                    }
                }
            }
        }
        // Content companions of text members already on disk.
        let mut i = 0;
        while i < set.len() {
            let r = set[i].clone();
            if is_text_companion(&r) {
                if let Some(bytes) = self.local_bytes(idx, &r) {
                    for extra in companions::content_companions(&r, &bytes, idx) {
                        if !set.contains(&extra) {
                            set.push(extra);
                        }
                    }
                }
            }
            i += 1;
        }
        set.sort();
        set.dedup();
        set
    }

    fn local_bytes(&self, idx: &SourceIndex, remote: &str) -> Option<Vec<u8>> {
        let row = idx.files.get(remote)?;
        if !self.is_cached(row) {
            return None;
        }
        std::fs::read(&row.path).ok()
    }

    fn set_paths(idx: &SourceIndex, set: &[String]) -> Vec<String> {
        set.iter()
            .filter_map(|r| Self::mirror_path(idx, r))
            .collect()
    }

    fn all_present(&self, idx: &SourceIndex, set: &[String]) -> bool {
        set.iter().all(|r| match idx.files.get(r) {
            Some(row) => self.is_cached(row) && Path::new(&row.path).is_file(),
            None => false,
        })
    }

    /// The row's cache columns with the in-place overlay applied.
    fn cache_view(&self, row: &NetFileRow) -> (bool, i64, Option<String>, Option<i64>) {
        match self.inner.overlay.lock().get(&row.path) {
            Some(Some((size, etag, mtime))) => (true, *size, etag.clone(), *mtime),
            Some(None) => (false, 0, None, None),
            None => (row.cached, row.cached_size, row.cached_etag.clone(), row.cached_mtime),
        }
    }

    fn is_cached(&self, row: &NetFileRow) -> bool {
        self.cache_view(row).0
    }

    /// Take a lease on mirror paths.
    pub fn lease(&self, paths: Vec<String>) -> Lease {
        let mut leases = self.inner.leases.lock();
        for p in &paths {
            *leases.entry(p.clone()).or_default() += 1;
        }
        drop(leases);
        Lease(Arc::new(LeaseInner {
            cache: self.inner.clone(),
            paths,
        }))
    }

    fn is_leased(&self, path: &str) -> bool {
        self.inner.leases.lock().contains_key(path)
    }

    /// The playback gate: is this track ready to hand to the decoder?
    pub fn prepare(&self, track_path: &str) -> Prepared {
        let base = base_of(track_path).to_string();
        let Some(src) = self.source_of(&base) else {
            return Prepared::Local;
        };
        let Some(idx) = self.index_of(&src) else {
            return Prepared::Local;
        };
        let Some(remote) = idx.by_path.get(&base).cloned() else {
            return Prepared::Unavailable("not in the server's listing".into());
        };
        let known = self.inner.sets.lock().get(&base).cloned();
        let set = known.unwrap_or_else(|| self.known_set(&idx, &remote));
        let complete_known = self.inner.sets.lock().contains_key(&base);
        if self.all_present(&idx, &set) && (complete_known || !needs_content_pass(&remote)) {
            let paths = Self::set_paths(&idx, &set);
            let _ = self.inner.db.lock().touch_net_files(&paths);
            return Prepared::Ready(self.lease(paths));
        }
        if self.inner.missing.lock().contains(&base) {
            return Prepared::Unavailable(tunante_core::i18n::tr(
                "Ha cambiado o ya no está en el servidor; se arreglará en la próxima actualización",
            ));
        }
        let state = self.state(&src);
        if !state.is_usable() {
            let name = self
                .inner
                .sources
                .lock()
                .get(&src)
                .map(|s| s.row.name.clone())
                .unwrap_or_default();
            return Prepared::Unavailable(match state {
                ConnState::Error(e) => format!("{name}: {e}"),
                _ => tunante_core::i18n::tr("{}: sin conexión").replace("{}", &name),
            });
        }
        let id = self.inner.seq.fetch_add(1, Ordering::Relaxed);
        self.inner.tickets.lock().insert(id, TicketState::Pending);
        self.enqueue(&src, &remote, Priority::Now, Some(id));
        Prepared::Pending(id)
    }

    pub fn poll_ticket(&self, id: u64) -> TicketStatus {
        let state = self.inner.tickets.lock().remove(&id);
        match state {
            Some(TicketState::Ready(paths)) => {
                let _ = self.inner.db.lock().touch_net_files(&paths);
                TicketStatus::Ready(self.lease(paths))
            }
            Some(TicketState::Failed(e)) => TicketStatus::Failed(e),
            Some(TicketState::Pending) => {
                self.inner.tickets.lock().insert(id, TicketState::Pending);
                let (done, total) = {
                    let running = self.inner.running.lock();
                    let job = running.iter().find(|(seq, ..)| *seq == id);
                    let _ = job;
                    let p = self.inner.progress.lock();
                    p.values().fold((0, 0), |(d, t), (a, b)| (d + a, t + b))
                };
                TicketStatus::Pending { done, total }
            }
            None => TicketStatus::Failed("ticket dropped".into()),
        }
    }

    /// The user moved on: cancel the ticket's `Now` request.
    pub fn drop_ticket(&self, id: u64) {
        self.inner.tickets.lock().remove(&id);
        self.inner.jobs.lock().retain(|j| j.ticket != Some(id));
        for (_, _, _, cancel) in self
            .inner
            .running
            .lock()
            .iter()
            .filter(|(seq, ..)| *seq == id)
        {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    /// The next tracks in play order: fetch their sets at `Next` priority,
    /// cancel prefetches that fell out, protect them from eviction.
    pub fn set_window(&self, track_paths: &[String]) {
        let bases: Vec<String> = track_paths
            .iter()
            .map(|p| base_of(p).to_string())
            .filter(|p| self.is_mirror_path(p))
            .collect();
        *self.inner.window.lock() = bases.clone();
        let wanted: HashSet<(String, String)> = bases
            .iter()
            .filter_map(|b| {
                let src = self.source_of(b)?;
                let idx = self.index_of(&src)?;
                Some((src, idx.by_path.get(b)?.clone()))
            })
            .collect();
        self.inner.jobs.lock().retain(|j| {
            j.prio != Priority::Next || wanted.contains(&(j.source.clone(), j.remote.clone()))
        });
        for (src, remote) in &wanted {
            self.enqueue(src, remote, Priority::Next, None);
        }
    }

    /// Fetch a set in the calling thread (indexer, export). Returns the
    /// mirror paths, leased by the caller through `lease` if it needs them.
    pub fn fetch_set_blocking(
        &self,
        track_path: &str,
        prio: Priority,
        cancel: &AtomicBool,
    ) -> Result<Vec<String>, NetError> {
        let base = base_of(track_path).to_string();
        let src = self.source_of(&base).ok_or(NetError::NotFound)?;
        let idx = self.index_of(&src).ok_or(NetError::NotFound)?;
        let remote = idx.by_path.get(&base).cloned().ok_or(NetError::NotFound)?;
        self.materialize(&src, &remote, prio, cancel)
    }

    /// Track files whose set finished downloading since the last call.
    pub fn take_materialized(&self) -> Vec<String> {
        std::mem::take(&mut *self.inner.materialized.lock())
    }

    /// A lease on a track's whole set if every file of it is in the mirror
    /// already; `None` otherwise. Never downloads.
    pub fn lease_cached_set(&self, track_path: &str) -> Option<Lease> {
        let base = base_of(track_path).to_string();
        let src = self.source_of(&base)?;
        let idx = self.index_of(&src)?;
        let remote = idx.by_path.get(&base).cloned()?;
        let set = self
            .inner
            .sets
            .lock()
            .get(&base)
            .cloned()
            .unwrap_or_else(|| self.known_set(&idx, &remote));
        let lease = self.lease(Self::set_paths(&idx, &set));
        self.all_present(&idx, &set).then_some(lease)
    }

    /// Fetch one file alone, without its set (folder art).
    pub fn fetch_file_blocking(&self, path: &str, prio: Priority, cancel: &AtomicBool) -> Result<(), NetError> {
        let src = self.source_of(path).ok_or(NetError::NotFound)?;
        let idx = self.index_of(&src).ok_or(NetError::NotFound)?;
        let remote = idx.by_path.get(path).cloned().ok_or(NetError::NotFound)?;
        self.download(&src, &idx, &remote, prio, cancel)?;
        if Path::new(path).extension().is_some() {
            self.inner.art_dirty.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Whether folder art arrived since the last call: the grid retries
    /// folders it had marked as having none.
    pub fn take_art_dirty(&self) -> bool {
        self.inner.art_dirty.swap(false, Ordering::Relaxed)
    }

    fn enqueue(&self, src: &str, remote: &str, prio: Priority, ticket: Option<u64>) {
        {
            let mut jobs = self.inner.jobs.lock();
            if let Some(j) = jobs
                .iter_mut()
                .find(|j| j.source == src && j.remote == remote)
            {
                if prio < j.prio {
                    j.prio = prio;
                }
                if ticket.is_some() {
                    j.ticket = ticket;
                }
            } else {
                let seq = ticket.unwrap_or_else(|| self.inner.seq.fetch_add(1, Ordering::Relaxed));
                jobs.push(Job {
                    seq,
                    prio,
                    source: src.to_string(),
                    remote: remote.to_string(),
                    ticket,
                    cancel: Arc::new(AtomicBool::new(false)),
                });
            }
        }
        if prio == Priority::Now {
            // Preempt: a busy pool cancels its least urgent background transfer.
            let running = self.inner.running.lock();
            if running.len() >= WORKERS {
                if let Some((_, _, _, cancel)) = running
                    .iter()
                    .filter(|(_, p, ..)| *p >= Priority::Index)
                    .max_by_key(|(_, p, ..)| *p)
                {
                    cancel.store(true, Ordering::Relaxed);
                }
            }
        }
        self.kick();
    }

    fn kick(&self) {
        let _g = self.inner.cv_lock.lock();
        self.inner.cv.notify_all();
    }

    fn take_job(&self) -> Option<Job> {
        let metered = self.inner.metered.load(Ordering::Relaxed);
        let background = self.inner.background.load(Ordering::Relaxed);
        let mut jobs = self.inner.jobs.lock();
        let mut sources = self.inner.sources.lock();
        let mut best: Option<usize> = None;
        for (i, j) in jobs.iter().enumerate() {
            if j.prio != Priority::Now && (metered || !background) {
                continue;
            }
            let Some(s) = sources.get(&j.source) else {
                continue;
            };
            if s.active >= PER_SOURCE || !s.state.is_usable() && j.prio != Priority::Now {
                continue;
            }
            if best
                .map(|b| (j.prio, j.seq) < (jobs[b].prio, jobs[b].seq))
                .unwrap_or(true)
            {
                best = Some(i);
            }
        }
        let job = jobs.remove(best?);
        if let Some(s) = sources.get_mut(&job.source) {
            s.active += 1;
        }
        Some(job)
    }

    fn worker(&self) {
        loop {
            let job = match self.take_job() {
                Some(j) => j,
                None => {
                    let g = self.inner.cv_lock.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = self.inner.cv.wait_timeout(g, Duration::from_secs(5));
                    continue;
                }
            };
            self.inner.running.lock().push((
                job.seq,
                job.prio,
                job.source.clone(),
                job.cancel.clone(),
            ));
            let result = self.materialize(&job.source, &job.remote, job.prio, &job.cancel);
            self.inner.running.lock().retain(|(s, ..)| *s != job.seq);
            if let Some(s) = self.inner.sources.lock().get_mut(&job.source) {
                s.active = s.active.saturating_sub(1);
            }
            match result {
                Ok(paths) => {
                    if let Some(t) = job.ticket {
                        let mut tickets = self.inner.tickets.lock();
                        if tickets.contains_key(&t) {
                            tickets.insert(t, TicketState::Ready(paths));
                        }
                    }
                }
                Err(NetError::Cancelled)
                    if job.ticket.is_none()
                        || self
                            .inner
                            .tickets
                            .lock()
                            .contains_key(&job.ticket.unwrap_or(0)) =>
                {
                    // Preempted, not abandoned: try again later.
                    if job.ticket.is_some() || job.prio != Priority::Next {
                        self.enqueue(&job.source, &job.remote, job.prio, job.ticket);
                    }
                }
                Err(e) => {
                    if matches!(e, NetError::NotFound | NetError::Changed) {
                        // The listing (or the server's index) is stale for
                        // this file: stop trying until the next refresh.
                        if let Some(p) = self.index_of(&job.source).and_then(|i| Self::mirror_path(&i, &job.remote)) {
                            self.inner.missing.lock().insert(p);
                        }
                    }
                    if let Some(t) = job.ticket {
                        let mut tickets = self.inner.tickets.lock();
                        if tickets.contains_key(&t) {
                            tickets.insert(t, TicketState::Failed(e.to_string()));
                        }
                    }
                    log::warn!("net: {}: {e}", job.remote);
                }
            }
            self.inner.dirty.store(true, Ordering::Relaxed);
            self.kick();
        }
    }

    /// Download a track's whole set; returns its mirror paths.
    fn materialize(
        &self,
        src: &str,
        remote: &str,
        prio: Priority,
        cancel: &AtomicBool,
    ) -> Result<Vec<String>, NetError> {
        let idx = self.index_of(src).ok_or(NetError::NotFound)?;
        let mut set = self.known_set(&idx, remote);
        let lease = self.lease(Self::set_paths(&idx, &set));
        let mut leases = vec![lease];
        let mut done: HashSet<String> = HashSet::new();
        loop {
            let pending: Vec<String> = set.iter().filter(|r| !done.contains(*r)).cloned().collect();
            if pending.is_empty() {
                break;
            }
            // The track first, then the rest.
            let mut order = pending.clone();
            order.sort_by_key(|r| if r == remote { 0 } else { 1 });
            for r in &order {
                if cancel.load(Ordering::Relaxed) {
                    return Err(NetError::Cancelled);
                }
                let idx = self.index_of(src).ok_or(NetError::NotFound)?;
                if idx.files.contains_key(r) {
                    self.download(src, &idx, r, prio, cancel)?;
                }
                done.insert(r.clone());
            }
            // Content pass: names only the downloaded bytes reveal.
            let idx = self.index_of(src).ok_or(NetError::NotFound)?;
            let mut extra: Vec<String> = Vec::new();
            for r in set.clone() {
                let Some(bytes) = self.local_bytes(&idx, &r) else {
                    continue;
                };
                if companions::family(&r) == Family::Psf || is_psf_lib(&r) {
                    let mut load = |rel: &str| self.local_bytes(&idx, rel);
                    let libs = companions::psf_lib_set(&r, &bytes, &*idx, &mut load);
                    if r == remote {
                        if let Some(path) = Self::mirror_path(&idx, &r) {
                            let deps = Self::set_paths(&idx, &libs);
                            let _ = self.inner.db.lock().set_net_deps(&path, &deps);
                        }
                    }
                    extra.extend(libs);
                } else if is_text_companion(&r) {
                    extra.extend(companions::content_companions(&r, &bytes, &*idx));
                }
            }
            let new: Vec<String> = extra.into_iter().filter(|e| !set.contains(e)).collect();
            if new.is_empty() {
                break;
            }
            leases.push(self.lease(Self::set_paths(&idx, &new)));
            set.extend(new);
            set.sort();
            set.dedup();
        }
        let idx = self.index_of(src).ok_or(NetError::NotFound)?;
        let paths = Self::set_paths(&idx, &set);
        if let Some(track_path) = Self::mirror_path(&idx, remote) {
            self.inner.sets.lock().insert(track_path.clone(), set);
            if idx.files.get(remote).is_some_and(|r| r.role == "track") {
                let mut m = self.inner.materialized.lock();
                if !m.contains(&track_path) {
                    m.push(track_path);
                }
            }
        }
        drop(leases);
        Ok(paths)
    }

    /// Download one file into the mirror through staging, unless the copy on
    /// disk already matches the listing.
    fn download(
        &self,
        src: &str,
        idx: &SourceIndex,
        remote: &str,
        prio: Priority,
        cancel: &AtomicBool,
    ) -> Result<(), NetError> {
        let row = idx.files.get(remote).ok_or(NetError::NotFound)?.clone();
        let target = PathBuf::from(&row.path);
        let (cached, cached_size, cached_etag, cached_mtime) = self.cache_view(&row);
        let valid = cached
            && cached_size == row.size
            && (row.etag.is_none() || cached_etag == row.etag)
            && (row.mtime.is_none() || cached_mtime == row.mtime || row.etag.is_some());
        if valid && target.is_file() {
            return Ok(());
        }
        let fs = self.fs(src)?;
        let stage_dir = self
            .inner
            .root
            .join(".staging")
            .join(src)
            .join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir_all(&stage_dir)?;
        let name = target
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_else(|| "file".into());
        let staging = stage_dir.join(name);
        let total = row.size.max(0) as u64;
        self.inner
            .progress
            .lock()
            .insert(row.path.clone(), (0, total));
        self.inner.dirty.store(true, Ordering::Relaxed);
        let result = (|| -> Result<u64, NetError> {
            let mut file = std::io::BufWriter::new(std::fs::File::create(&staging)?);
            let expect = Validator {
                size: total,
                mtime: row.mtime,
                etag: row.etag.clone(),
            };
            let mut last = Instant::now();
            let n = fs.read(remote, None, Some(&expect), &mut file, &mut |done| {
                if last.elapsed() > Duration::from_millis(200) {
                    last = Instant::now();
                    self.inner
                        .progress
                        .lock()
                        .insert(row.path.clone(), (done, total));
                    self.inner.dirty.store(true, Ordering::Relaxed);
                }
                if cancel.load(Ordering::Relaxed) {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })?;
            file.flush()?;
            Ok(n)
        })();
        self.inner.progress.lock().remove(&row.path);
        let n = match result {
            Ok(n) => n,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&stage_dir);
                self.report_error(src, &e);
                return Err(e);
            }
        };
        if n != total {
            let _ = std::fs::remove_dir_all(&stage_dir);
            return Err(NetError::Changed);
        }
        if self.is_leased(&row.path) && target.is_file() {
            // A core may reopen the old copy on its next seek: swap later.
            self.inner.deferred.lock().push(Deferred {
                staging,
                target,
                path: row.path.clone(),
                size: row.size,
                etag: row.etag.clone(),
                mtime: row.mtime,
            });
            return Ok(());
        }
        self.install(&staging, &target)?;
        let _ = std::fs::remove_dir_all(&stage_dir);
        self.mark_cached(src, &row.path, row.size, row.etag.as_deref(), row.mtime);
        self.evict(prio == Priority::Index);
        Ok(())
    }

    fn install(&self, staging: &Path, target: &Path) -> Result<(), NetError> {
        if let Some(dir) = target.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::rename(staging, target).or_else(|_| {
            std::fs::copy(staging, target)
                .map(|_| ())
                .and_then(|_| std::fs::remove_file(staging))
        })?;
        Ok(())
    }

    fn mark_cached(
        &self,
        src: &str,
        path: &str,
        size: i64,
        etag: Option<&str>,
        mtime: Option<i64>,
    ) {
        let _ = self
            .inner
            .db
            .lock()
            .set_net_file_cached(path, true, size, etag, mtime);
        let _ = src;
        self.inner
            .overlay
            .lock()
            .insert(path.to_string(), Some((size, etag.map(String::from), mtime)));
        self.inner.dirty.store(true, Ordering::Relaxed);
    }

    fn mark_uncached(&self, path: &str) {
        let _ = self
            .inner
            .db
            .lock()
            .set_net_file_cached(path, false, 0, None, None);
        self.inner.overlay.lock().insert(path.to_string(), None);
        self.inner
            .sets
            .lock()
            .retain(|_, set| !set.iter().any(|_| false));
        self.inner.dirty.store(true, Ordering::Relaxed);
    }
}

/// Swap in re-downloaded copies whose old file is no longer leased.
fn apply_deferred(inner: &Arc<Inner>) {
    let ready: Vec<Deferred> = {
        let leases = inner.leases.lock();
        let mut d = inner.deferred.lock();
        let (ready, keep): (Vec<_>, Vec<_>) =
            d.drain(..).partition(|x| !leases.contains_key(&x.path));
        *d = keep;
        ready
    };
    if ready.is_empty() {
        return;
    }
    let cache = NetCache {
        inner: inner.clone(),
    };
    for d in ready {
        if cache.install(&d.staging, &d.target).is_ok() {
            if let Some(src) = cache.source_of(&d.path) {
                cache.mark_cached(&src, &d.path, d.size, d.etag.as_deref(), d.mtime);
            }
        }
        if let Some(dir) = d.staging.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

impl NetCache {
    // ---------------------------------------------------------------- eviction

    fn protected(&self) -> HashSet<String> {
        let mut out: HashSet<String> = self.inner.leases.lock().keys().cloned().collect();
        let window = self.inner.window.lock().clone();
        let sets = self.inner.sets.lock();
        for w in window {
            out.insert(w.clone());
            if let (Some(src), Some(set)) = (self.source_of(&w), sets.get(&w)) {
                if let Some(idx) = self.index_of(&src) {
                    out.extend(Self::set_paths(&idx, set));
                }
            }
        }
        out
    }

    /// Bring usage down to 90 % of the cap. `index_trigger`: only files
    /// nobody played, never art (indexing must not push out what was played).
    pub fn evict(&self, index_trigger: bool) {
        let cap = self.inner.cap.load(Ordering::Relaxed);
        if cap == 0 {
            return;
        }
        let (used, _) = self.usage();
        if used <= cap {
            return;
        }
        let target = cap / 10 * 9;
        let protected = self.protected();
        let candidates = self
            .inner
            .db
            .lock()
            .net_eviction_candidates()
            .unwrap_or_default();
        let mut used = used;
        for c in candidates {
            if used <= target {
                break;
            }
            if index_trigger && (c.last_used_at.is_some() || c.role == "art") {
                continue;
            }
            if protected.contains(&c.path) {
                continue;
            }
            let _ = std::fs::remove_file(&c.path);
            self.mark_uncached(&c.path);
            used = used.saturating_sub(c.cached_size.max(0) as u64);
        }
    }

    /// Delete every cached file except pins and what is in use (leases, the
    /// prefetch window), and empty `.staging`, `.probe` and `.orphans`.
    /// Returns the bytes freed.
    pub fn clear(&self) -> u64 {
        let protected = self.protected();
        let all = self.inner.db.lock().all_net_files().unwrap_or_default();
        let mut freed = 0u64;
        for f in all {
            if f.cached && !f.pinned && f.role != "local_art" && !protected.contains(&f.path) {
                freed += std::fs::metadata(&f.path).map(|m| m.len()).unwrap_or(0);
                let _ = std::fs::remove_file(&f.path);
                self.mark_uncached(&f.path);
            }
        }
        // Staging holds downloads in flight: only folders nobody writes to.
        let busy = !self.inner.running.lock().is_empty();
        for dir in [".probe", ".orphans"].into_iter().chain((!busy).then_some(".staging")) {
            let d = self.inner.root.join(dir);
            freed += dir_size(&d);
            let _ = std::fs::remove_dir_all(&d);
        }
        self.inner.dirty.store(true, Ordering::Relaxed);
        freed
    }

    /// Delete one source's cached files (pins included only if `pins`).
    /// Returns the bytes freed.
    pub fn clear_source(&self, source_id: &str) -> u64 {
        let protected = self.protected();
        let all = self
            .inner
            .db
            .lock()
            .net_files(source_id)
            .unwrap_or_default();
        let mut freed = 0u64;
        for f in all {
            if f.cached && !f.pinned && f.role != "local_art" && !protected.contains(&f.path) {
                freed += std::fs::metadata(&f.path).map(|m| m.len()).unwrap_or(0);
                let _ = std::fs::remove_file(&f.path);
                self.mark_uncached(&f.path);
            }
        }
        freed
    }

    /// A cached copy no longer matches the server: drop it (deferred while
    /// it is in use).
    pub fn invalidate(&self, path: &str) {
        if self.is_leased(path) {
            return;
        }
        let _ = std::fs::remove_file(path);
        self.mark_uncached(path);
    }

    // ---------------------------------------------------------------- pins

    pub fn pin(&self, source_id: &str, kind: &str, target: &str) {
        let _ = self.inner.db.lock().add_net_pin(source_id, kind, target);
        self.recompute_pins(source_id);
    }

    pub fn unpin(&self, source_id: &str, kind: &str, target: &str) {
        let _ = self.inner.db.lock().remove_net_pin(source_id, kind, target);
        self.recompute_pins(source_id);
    }

    pub fn pins(&self, source_id: &str) -> Vec<(String, String)> {
        self.inner.db.lock().net_pins(source_id).unwrap_or_default()
    }

    /// Derive `net_files.pinned` from the pin table, and queue what is
    /// missing at `Offline` priority.
    pub fn recompute_pins(&self, source_id: &str) {
        let Some(idx) = self.index_of(source_id) else {
            return;
        };
        let pins = self.pins(source_id);
        let mut pinned: HashSet<String> = HashSet::new();
        let mut tracks: Vec<String> = Vec::new();
        for (kind, target) in &pins {
            match kind.as_str() {
                "track" => {
                    if let Some(r) = idx.by_path.get(base_of(target)) {
                        tracks.push(r.clone());
                    }
                }
                "dir" | "source" => {
                    let prefix = if target.is_empty() {
                        String::new()
                    } else {
                        format!("{target}/")
                    };
                    for (r, row) in &idx.files {
                        if (prefix.is_empty() || r.starts_with(&prefix)) && row.role == "track" {
                            tracks.push(r.clone());
                        }
                    }
                }
                _ => {}
            }
        }
        for t in &tracks {
            for r in self.known_set(&idx, t) {
                if let Some(p) = Self::mirror_path(&idx, &r) {
                    pinned.insert(p);
                }
            }
        }
        let list: Vec<String> = pinned.into_iter().collect();
        let _ = self.inner.db.lock().set_net_files_pinned(source_id, &list);
        self.reload_index(source_id);
        for t in tracks {
            let idx = self.index_of(source_id);
            let missing = idx
                .as_ref()
                .map(|i| !self.all_present(i, &self.known_set(i, &t)))
                .unwrap_or(false);
            if missing {
                self.enqueue(source_id, &t, Priority::Offline, None);
            }
        }
    }

    /// Fetch a whole folder (the "Descargar carpeta" action).
    pub fn fetch_dir(&self, source_id: &str, remote_dir: &str) {
        let Some(idx) = self.index_of(source_id) else {
            return;
        };
        let _ = self
            .inner
            .db
            .lock()
            .set_net_dir_whole(source_id, remote_dir);
        for name in idx.files_in(remote_dir) {
            let r = crate::backend::join(remote_dir, &name);
            self.enqueue(source_id, &r, Priority::Offline, None);
        }
    }

    // ---------------------------------------------------------------- startup

    /// Empty staging; rows whose file is gone go back to remote; files in the
    /// mirror without a row move to `.orphans` (never deleted).
    fn reconcile(&self) {
        let _ = std::fs::remove_dir_all(self.inner.root.join(".staging"));
        let _ = std::fs::remove_dir_all(self.inner.root.join(".probe"));
        let _ = std::fs::remove_dir_all(self.inner.root.join(".index"));
        let all = self.inner.db.lock().all_net_files().unwrap_or_default();
        let mut known: HashSet<PathBuf> = HashSet::new();
        for f in &all {
            known.insert(PathBuf::from(&f.path));
            if f.cached && !Path::new(&f.path).is_file() {
                self.mark_uncached(&f.path);
            }
        }
        for id in self.source_ids() {
            let root = self.inner.root.join(&id);
            let mut stack = vec![root.clone()];
            while let Some(dir) = stack.pop() {
                let Ok(rd) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for e in rd.flatten() {
                    let p = e.path();
                    match e.file_type() {
                        Ok(t) if t.is_dir() => stack.push(p),
                        Ok(t) if t.is_file() && !known.contains(&p) => {
                            if let Ok(rel) = p.strip_prefix(&self.inner.root) {
                                let dest = self.inner.root.join(".orphans").join(rel);
                                if let Some(d) = dest.parent() {
                                    let _ = std::fs::create_dir_all(d);
                                }
                                let _ = std::fs::rename(&p, &dest);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        self.evict(false);
        self.inner.dirty.store(true, Ordering::Relaxed);
    }

    /// Bytes downloaded so far for a ticket, for "Cargando…".
    pub fn ticket_progress(&self) -> (u64, u64) {
        self.inner
            .progress
            .lock()
            .values()
            .fold((0, 0), |(d, t), (a, b)| (d + a, t + b))
    }

    pub fn db(&self) -> parking_lot::MutexGuard<'_, Database> {
        self.inner.db.lock()
    }

    pub fn now() -> i64 {
        now_secs()
    }
}

/// Bytes under `dir`, recursively; 0 when it does not exist.
fn dir_size(dir: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    rd.flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => dir_size(&e.path()),
            Ok(_) => e.metadata().map(|m| m.len()).unwrap_or(0),
            Err(_) => 0,
        })
        .sum()
}

fn is_text_companion(remote: &str) -> bool {
    let l = remote.to_ascii_lowercase();
    l.ends_with(".txth") || l.ends_with(".txtp") || l.ends_with(".txtm")
}

fn is_psf_lib(remote: &str) -> bool {
    remote.to_ascii_lowercase().ends_with("lib")
}

/// Whether a track's set can only be known after reading its bytes.
fn needs_content_pass(remote: &str) -> bool {
    companions::family(remote) == Family::Psf || is_text_companion(remote)
}
