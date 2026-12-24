//! Indexing a network source. With a server index (`.tunante-index`, written
//! by `tunante --index` on the machine that has the files) the index is the
//! listing: see [`crate::scan_index`]. Without one, the tree is listed into
//! `net_dirs` and `net_files` and every track file gets a names-only row.
//! Nothing here downloads a music file: tags and durations of an unindexed
//! file come from [`probe_played`], once it was played or pinned.
//! See `docs/network-folder-plan.md` §3.
//!
//! Nothing here ever deletes on a doubtful listing: a folder that failed to
//! list keeps its rows, and a folder that lists empty or vanished while it
//! had tracks is held until the user confirms ([`confirm_remove_dirs`]).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tunante_core::db::models::Track;
use tunante_core::db::net::{NetDirRow, NetFileRow, NetSourceRow};
use tunante_core::db::Database;
use tunante_core::vgm_path;
use tunante_net::backend::{join, parent};
use tunante_net::cache::NetCache;
use tunante_net::{mirror, NetError, RemoteFs};

use crate::scan::{flavor_of, PROBE_TIMEOUT};
use crate::ProbeOpts;

/// Prefix of the error returned when the source root lists nothing while it
/// had tracks. Nothing is removed until [`confirm_remove_dirs`] with `""`.
pub const EMPTY_ROOT: &str = "remote folder lists nothing";
pub use crate::scan_index::NO_INDEX;

/// A folder whose tracks are kept although the server no longer shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldDir {
    pub remote_dir: String,
    /// Track files (not rows) recorded under it.
    pub track_files: usize,
    /// Missing from its parent's listing, rather than listing zero entries.
    pub vanished: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ScanSummary {
    pub dirs_listed: usize,
    pub files_listed: usize,
    /// Listings that failed (kept untouched).
    pub failed_dirs: Vec<String>,
    /// Empty or vanished folders that had tracks: the UI asks before removing.
    pub held_dirs: Vec<HeldDir>,
    pub stubs_added: usize,
    pub removed_tracks: usize,
    pub cancelled: bool,
    /// Where the server index was found ("" for the source's own folder,
    /// else the server folder that holds it); `None` without one.
    pub index_at: Option<String>,
    /// The index had not changed since the last import: nothing was done.
    pub index_unchanged: bool,
    /// Track files whose rows came from the index.
    pub index_matched: usize,
    /// Track files the index lists without usable rows (not probed on the
    /// server, or probed at another size): names-only rows.
    pub index_stale: usize,
}

/// Index one source. `on_progress(done, total)` counts directories while
/// listing, or files while importing an index.
pub fn scan_remote(
    db: &Database,
    cache: &NetCache,
    source_id: &str,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(u32, u32),
) -> Result<ScanSummary, String> {
    cache.set_indexing(source_id, 0, 0);
    let result = run(db, cache, source_id, cancel, &mut on_progress);
    cache.reload_index(source_id);
    cache.clear_indexing(source_id);
    result
}

/// Remove held folders after the user confirmed: their tracks (ratings kept
/// as tombstones first), their net rows and their mirror files. `""` is the
/// source root. The caller reloads the cache's index afterwards.
pub fn confirm_remove_dirs(db: &Database, source_id: &str, dirs: &[String]) -> Result<usize, String> {
    let src = db
        .net_source(source_id)
        .map_err(|e| e.to_string())?
        .ok_or("unknown network source")?;
    let mirror_root = PathBuf::from(&src.mirror_root);
    let rows = db.net_files(source_id).map_err(|e| e.to_string())?;
    let old_dirs: HashMap<String, NetDirRow> = db
        .net_dirs(source_id)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|d| (d.remote_dir.clone(), d))
        .collect();
    let mut removed = 0usize;
    db.begin().map_err(|e| e.to_string())?;
    let result = (|| -> Result<(), String> {
        for dir in dirs {
            let mirror_abs = match old_dirs.get(dir) {
                Some(d) => abs(&mirror_root, &d.mirror_dir),
                None if dir.is_empty() => mirror_root.clone(),
                None => continue,
            };
            for row in &rows {
                let under = match &row.remote_path {
                    Some(r) => in_subtree(r, dir),
                    None => Path::new(&row.path).starts_with(&mirror_abs),
                };
                if !under {
                    continue;
                }
                if row.role == "track" {
                    write_tombstones(db, source_id, row);
                    let paths = db.track_paths_for_file(&row.path).map_err(|e| e.to_string())?;
                    removed += db.remove_tracks_by_paths(&paths).map_err(|e| e.to_string())?;
                }
                if row.cached || row.role == "local_art" {
                    let _ = std::fs::remove_file(&row.path);
                }
                if row.remote_path.is_none() {
                    db.delete_net_file(&row.path).map_err(|e| e.to_string())?;
                }
            }
            db.delete_net_dir_subtree(source_id, dir).map_err(|e| e.to_string())?;
            if dir.is_empty() {
                if let Ok(rd) = std::fs::read_dir(&mirror_abs) {
                    for e in rd.flatten() {
                        let _ = std::fs::remove_dir_all(e.path());
                    }
                }
            } else {
                let _ = std::fs::remove_dir_all(&mirror_abs);
            }
        }
        Ok(())
    })();
    match result {
        Ok(()) => db.commit().map_err(|e| e.to_string())?,
        Err(e) => {
            let _ = db.commit();
            return Err(e);
        }
    }
    let _ = db.invalidate_classifier_everywhere();
    Ok(removed)
}

// ------------------------------------------------------------------ helpers

/// Bounded write transactions, so neither the UI's connection nor the
/// cache's (5 s busy timeout) waits long on this one.
pub(crate) struct Batch<'a> {
    db: &'a Database,
    open: bool,
    pub(crate) rows: usize,
    started: Instant,
    max_rows: usize,
    max_time: Duration,
}

impl<'a> Batch<'a> {
    /// 100 rows or 50 ms: the listing, which waits on the network between.
    pub(crate) fn new(db: &'a Database) -> Self {
        Self::with_limits(db, 100, Duration::from_millis(50))
    }

    pub(crate) fn with_limits(db: &'a Database, max_rows: usize, max_time: Duration) -> Self {
        Batch { db, open: false, rows: 0, started: Instant::now(), max_rows, max_time }
    }

    pub(crate) fn write(&mut self) {
        if !self.open {
            self.open = self.db.begin().is_ok();
            self.rows = 0;
            self.started = Instant::now();
        }
        self.rows += 1;
    }

    /// Short transactions only: the UI's own connection writes too (the
    /// session, settings), and SQLite makes it sleep while one is open.
    pub(crate) fn maybe_commit(&mut self) {
        if self.open && (self.rows >= self.max_rows || self.started.elapsed() > self.max_time) {
            self.commit();
        }
    }

    pub(crate) fn commit(&mut self) {
        if self.open {
            let _ = self.db.commit();
            self.open = false;
        }
    }
}

impl Drop for Batch<'_> {
    fn drop(&mut self) {
        self.commit();
    }
}

/// An absolute mirror path from the mirror root and a '/'-separated relative one.
pub(crate) fn abs(root: &Path, rel: &str) -> PathBuf {
    rel.split('/').filter(|c| !c.is_empty()).fold(root.to_path_buf(), |p, c| p.join(c))
}

pub(crate) fn name_of(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

/// Whether `rel` lies in `dir` or below it ("" is the root).
pub(crate) fn in_subtree(rel: &str, dir: &str) -> bool {
    dir.is_empty() || rel.len() > dir.len() && rel.starts_with(dir) && rel.as_bytes()[dir.len()] == b'/'
}

pub(crate) fn ext_of(name: &str) -> String {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default()
}

pub(crate) fn stem_of(name: &str) -> &str {
    match name.rfind('.') {
        Some(i) if i > 0 => &name[..i],
        _ => name,
    }
}

pub(crate) fn write_tombstones(db: &Database, source_id: &str, row: &NetFileRow) {
    let Some(remote) = &row.remote_path else { return };
    let name = name_of(remote);
    for (path, rating) in db.rated_rows_for_file(&row.path).unwrap_or_default() {
        let sub = vgm_path::parse_vgm_path(&path).1.map(|n| n as i64);
        let _ = db.add_rating_tombstone(source_id, name, sub, row.size, row.etag.as_deref(), rating);
    }
}

/// Give back kept ratings to rows that did not exist before.
pub(crate) fn apply_tombstones(db: &Database, source_id: &str, row: &NetFileRow, new_paths: &[String]) {
    if new_paths.is_empty() {
        return;
    }
    let Some(remote) = &row.remote_path else { return };
    let kept = db
        .take_rating_tombstones(source_id, name_of(remote), row.size, row.etag.as_deref())
        .unwrap_or_default();
    for (sub, rating) in kept {
        let path = match sub {
            Some(n) => vgm_path::build_vgm_path(&row.path, n as usize),
            None => row.path.clone(),
        };
        if new_paths.contains(&path) {
            let _ = db.set_rating_by_path(&path, rating);
        }
    }
}

/// Names the readers fall back to, mapped from mirror names to remote ones.
struct Names {
    source_id: String,
    source_name: String,
    mirror_parent: String,
    remote_parent: String,
    mirror_stem: String,
    remote_stem: String,
}

impl Names {
    fn fix(&self, t: &mut Track) {
        if t.album == self.source_id {
            t.album = self.source_name.clone();
        } else if t.album == self.mirror_parent && self.mirror_parent != self.remote_parent {
            t.album = self.remote_parent.clone();
        }
        if self.mirror_stem != self.remote_stem {
            if t.title == self.mirror_stem {
                t.title = self.remote_stem.clone();
            } else {
                let (m, _) = vgm_path::title_and_track_from_stem(&self.mirror_stem);
                if t.title == m {
                    t.title = vgm_path::title_and_track_from_stem(&self.remote_stem).0;
                }
            }
        }
    }
}

pub(crate) fn remote_parent_name(remote: &str, source_name: &str) -> String {
    let p = parent(remote);
    if p.is_empty() {
        source_name.to_string()
    } else {
        name_of(p).to_string()
    }
}

// ------------------------------------------------------------------ the scan

fn run(
    db: &Database,
    cache: &NetCache,
    source_id: &str,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(u32, u32),
) -> Result<ScanSummary, String> {
    let src = db
        .net_source(source_id)
        .map_err(|e| e.to_string())?
        .ok_or("unknown network source")?;
    let fs = cache.fs(source_id).map_err(|e| e.to_string())?;
    let mut summary = ScanSummary::default();
    match crate::scan_index::find(&fs, &src).map_err(|e| e.to_string())? {
        Some(found) => {
            crate::scan_index::import(db, cache, &src, found, cancel, on_progress, &mut summary)?;
            return Ok(summary);
        }
        None => {
            log::info!("net scan: {}: no server index; listing the folders (names only)", src.name);
            let _ = db.set_net_source_index_validator(source_id, Some(crate::scan_index::NO_INDEX));
        }
    }
    log::info!("net scan: {}: listing starts", src.name);
    list_tree(db, cache, &*fs, &src, cancel, on_progress, &mut summary)?;
    log::info!(
        "net scan: {}: listing ends: {} folders listed, {} failed, {} held, {} files, {} names-only rows added",
        src.name, summary.dirs_listed, summary.failed_dirs.len(), summary.held_dirs.len(), summary.files_listed,
        summary.stubs_added
    );
    Ok(summary)
}

struct DirJob {
    remote: String,
    mirror: String,
    etag: Option<String>,
}

/// §3.1. Returns the remote dirs whose subtrees were not listed successfully
/// (failed or held): their files are left alone by the probe pass too.
fn list_tree(
    db: &Database,
    cache: &NetCache,
    fs: &dyn RemoteFs,
    src: &tunante_core::db::net::NetSourceRow,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(u32, u32),
    summary: &mut ScanSummary,
) -> Result<Vec<String>, String> {
    let source_id = src.id.as_str();
    let mirror_root = PathBuf::from(&src.mirror_root);
    let old_files: HashMap<String, NetFileRow> = db
        .net_files(source_id)
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter_map(|r| Some((r.remote_path.clone()?, r)))
        .collect();
    let mut files_by_dir: HashMap<String, Vec<String>> = HashMap::new();
    for r in old_files.keys() {
        files_by_dir.entry(parent(r).to_string()).or_default().push(r.clone());
    }
    let old_dirs: HashMap<String, NetDirRow> = db
        .net_dirs(source_id)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|d| (d.remote_dir.clone(), d))
        .collect();
    let mut dirs_by_parent: HashMap<String, Vec<String>> = HashMap::new();
    for d in old_dirs.keys().filter(|d| !d.is_empty()) {
        dirs_by_parent.entry(parent(d).to_string()).or_default().push(d.clone());
    }
    let track_files_under = |dir: &str| {
        old_files
            .iter()
            .filter(|(r, row)| row.role == "track" && in_subtree(r, dir))
            .count()
    };

    let mut batch = Batch::new(db);
    let mut blocked: Vec<String> = Vec::new();
    let mut offline_in_a_row = 0u32;
    let mut invalidate: Vec<String> = Vec::new();
    let mut forgotten_dirs: Vec<PathBuf> = Vec::new();
    let mut classifier_dirty = false;
    let mut queue: VecDeque<DirJob> = VecDeque::new();
    queue.push_back(DirJob { remote: String::new(), mirror: String::new(), etag: None });

    let hold = |batch: &mut Batch, dir: &str, vanished: bool, summary: &mut ScanSummary, blocked: &mut Vec<String>| {
        if let Some(d) = old_dirs.get(dir) {
            batch.write();
            let mut d = d.clone();
            d.empty_listings += 1;
            let _ = db.upsert_net_dir(&d);
        }
        summary.held_dirs.push(HeldDir {
            remote_dir: dir.to_string(),
            track_files: track_files_under(dir),
            vanished,
        });
        blocked.push(dir.to_string());
    };

    while let Some(job) = queue.pop_front() {
        if cancel.load(Ordering::Relaxed) {
            summary.cancelled = true;
            break;
        }
        let done = summary.dirs_listed as u32;
        let total = (summary.dirs_listed + queue.len() + 1) as u32;
        cache.set_indexing(source_id, done, total);
        on_progress(done, total);

        // Never hold the write lock across the network.
        batch.commit();
        // One retry: a slow server answers a big folder's PROPFIND late, and
        // a timeout reads as Offline although the server is up.
        let listed = fs.list(&job.remote).or_else(|e| match e {
            NetError::Offline(_) | NetError::Io(_) => fs.list(&job.remote),
            other => Err(other),
        });
        let entries = match listed {
            Ok(e) => {
                offline_in_a_row = 0;
                e
            }
            Err(e) => {
                let needs_user = matches!(
                    e,
                    NetError::Auth
                        | NetError::HostKeyMismatch { .. }
                        | NetError::HostKeyUnknown { .. }
                        | NetError::Tls { .. }
                );
                if matches!(e, NetError::Offline(_)) {
                    offline_in_a_row += 1;
                }
                // The root, a credential problem, or a server that stopped
                // answering altogether end the listing; one folder does not.
                if job.remote.is_empty() || needs_user || offline_in_a_row >= 5 {
                    log::warn!("net scan: listing {:?} failed, stopping: {e}", job.remote);
                    return Err(e.to_string());
                }
                // Its rows stay as last listed, and stay probe-able.
                log::warn!("net scan: listing {:?} failed, keeping its rows: {e}", job.remote);
                summary.failed_dirs.push(job.remote.clone());
                continue;
            }
        };
        summary.dirs_listed += 1;

        // A root that lists nothing is an error whatever it held; a subfolder
        // only matters if it had tracks.
        let root_emptied = job.remote.is_empty() && !old_files.is_empty();
        if entries.is_empty() && (root_emptied || track_files_under(&job.remote) > 0) {
            hold(&mut batch, &job.remote, false, summary, &mut blocked);
            if job.remote.is_empty() {
                let n = track_files_under("");
                return Err(format!("{EMPTY_ROOT}; {n} track files kept"));
            }
            continue;
        }

        // Mirror names, keeping those recorded for names seen before.
        let names: Vec<String> = entries.iter().map(|e| e.name().to_string()).collect();
        let mut known: HashMap<String, String> = HashMap::new();
        for r in files_by_dir.get(&job.remote).into_iter().flatten() {
            if let Some(m) = Path::new(&old_files[r].path).file_name() {
                known.insert(name_of(r).to_string(), m.to_string_lossy().into_owned());
            }
        }
        for d in dirs_by_parent.get(&job.remote).into_iter().flatten() {
            known.insert(name_of(d).to_string(), name_of(&old_dirs[d].mirror_dir).to_string());
        }
        let assigned = mirror::assign_names(&names, &known);
        let dir_abs = abs(&mirror_root, &job.mirror);
        if let Err(e) = std::fs::create_dir_all(&dir_abs) {
            log::warn!("net scan: creating {}: {e}", dir_abs.display());
        }

        let file_names: Vec<String> = entries.iter().filter(|e| !e.is_dir).map(|e| e.name().to_string()).collect();
        let art = tunante_art::folder::pick_folder_image(&file_names);
        let total_size: u64 = entries.iter().filter(|e| !e.is_dir).map(|e| e.size).sum();
        let mut listed_files: HashSet<&str> = HashSet::new();
        let mut listed_dirs: HashSet<&str> = HashSet::new();

        for e in &entries {
            let name = e.name();
            let mirror_name = assigned.get(name).cloned().unwrap_or_else(|| mirror::legal_name(name));
            if e.is_dir {
                listed_dirs.insert(e.path.as_str());
                let mirror = match old_dirs.get(&e.path) {
                    Some(d) => d.mirror_dir.clone(),
                    None => {
                        if mirror::is_renamed(name, &mirror_name) {
                            classifier_dirty = true;
                        }
                        join(&job.mirror, &mirror_name)
                    }
                };
                let unchanged = src.dir_etags_propagate
                    && e.etag.is_some()
                    && old_dirs.get(&e.path).is_some_and(|d| d.etag == e.etag);
                if !unchanged {
                    queue.push_back(DirJob { remote: e.path.clone(), mirror, etag: e.etag.clone() });
                }
                continue;
            }
            listed_files.insert(e.path.as_str());
            summary.files_listed += 1;
            let path = abs(&mirror_root, &join(&job.mirror, &mirror_name)).to_string_lossy().into_owned();
            let role = if vgm_path::is_audio_file(Path::new(name)) {
                "track"
            } else if art.as_deref() == Some(name) {
                "art"
            } else {
                "other"
            };
            if let Some(o) = old_files.get(&e.path) {
                let changed = o.size != e.size as i64
                    || o.mtime != e.mtime
                    || (o.etag.is_some() && e.etag.is_some() && o.etag != e.etag);
                if changed && o.cached {
                    invalidate.push(o.path.clone());
                }
            }
            let row = NetFileRow {
                path: path.clone(),
                source_id: source_id.to_string(),
                remote_path: Some(e.path.clone()),
                size: e.size as i64,
                mtime: e.mtime,
                etag: e.etag.clone(),
                role: role.to_string(),
                ..Default::default()
            };
            batch.write();
            if let Err(err) = db.upsert_net_file_listing(&row) {
                log::warn!("net scan: {}: {err}", e.path);
            }

            // A names-only row for every track file with none yet.
            if role == "track" && db.track_paths_for_file(&path).map(|v| v.is_empty()).unwrap_or(false) {
                batch.write();
                if add_stub(db, src, &row) {
                    summary.stubs_added += 1;
                }
            }
            batch.maybe_commit();
        }

        // Single files gone from a folder that listed fine (§3.4).
        for r in files_by_dir.get(&job.remote).into_iter().flatten() {
            if listed_files.contains(r.as_str()) {
                continue;
            }
            let row = &old_files[r];
            if row.role == "local_art" {
                continue;
            }
            batch.write();
            if row.role == "track" {
                write_tombstones(db, source_id, row);
                let paths = db.track_paths_for_file(&row.path).unwrap_or_default();
                summary.removed_tracks += db.remove_tracks_by_paths(&paths).unwrap_or(0);
            }
            let _ = db.delete_net_file(&row.path);
            if row.cached {
                invalidate.push(row.path.clone());
            }
            batch.maybe_commit();
        }

        // Folders gone from the listing: held if they had tracks.
        for d in dirs_by_parent.get(&job.remote).into_iter().flatten() {
            if listed_dirs.contains(d.as_str()) {
                continue;
            }
            if track_files_under(d) > 0 {
                hold(&mut batch, d, true, summary, &mut blocked);
                continue;
            }
            batch.write();
            for (_, row) in old_files.iter().filter(|(r, _)| in_subtree(r, d)) {
                if row.cached {
                    invalidate.push(row.path.clone());
                }
            }
            let _ = db.delete_net_dir_subtree(source_id, d);
            forgotten_dirs.push(abs(&mirror_root, &old_dirs[d].mirror_dir));
            classifier_dirty = true;
        }

        batch.write();
        let _ = db.upsert_net_dir(&NetDirRow {
            source_id: source_id.to_string(),
            remote_dir: job.remote.clone(),
            mirror_dir: job.mirror.clone(),
            etag: job.etag.clone(),
            total_size: total_size as i64,
            whole_dir: false,
            empty_listings: 0,
        });
        batch.maybe_commit();
    }
    batch.commit();
    drop(batch);

    if classifier_dirty {
        let _ = db.invalidate_classifier_everywhere();
    }
    // The cache writes through its own connection: only after our commit.
    for p in &invalidate {
        cache.invalidate(p);
    }
    for d in &forgotten_dirs {
        remove_empty_dirs(d);
    }
    Ok(blocked)
}

/// The row a track file has until it is played (or an index describes it):
/// its name, its folder, its codec, no duration. One row at the base path
/// even for formats that hold subsongs.
pub(crate) fn names_only_track(row: &NetFileRow, source_name: &str) -> Track {
    let remote = row.remote_path.as_deref().unwrap_or_default();
    let name = name_of(remote);
    let ext = ext_of(name);
    let stem = stem_of(name);
    let (title, track_number) = if vgm_path::parses_title_from_name(&ext) {
        vgm_path::title_and_track_from_stem(stem)
    } else {
        (stem.to_string(), None)
    };
    Track {
        id: uuid::Uuid::new_v4().to_string(),
        path: row.path.clone(),
        title,
        album: remote_parent_name(remote, source_name),
        track_number,
        duration_ms: 0,
        codec: vgm_path::codec_from_extension(Path::new(name)),
        file_size: row.size,
        modified_at: row.mtime.unwrap_or(0),
        ..Default::default()
    }
}

/// Insert a names-only row for `row` and give back kept ratings.
pub(crate) fn add_stub(db: &Database, src: &NetSourceRow, row: &NetFileRow) -> bool {
    if db.insert_track(&names_only_track(row, &src.name)).is_err() {
        return false;
    }
    apply_tombstones(db, &src.id, row, std::slice::from_ref(&row.path));
    true
}

/// Make `tracks` the rows of one mirror file: insert them (ids kept by
/// path), move playlist entries from a names-only row at the base path to
/// the first subsong before that row goes, remove rows the file no longer
/// has, give back kept ratings and stamp the file. `existing` is the file's
/// track paths before. Returns false if a row did not go in (not stamped).
pub(crate) fn replace_file_rows(
    db: &Database,
    source_id: &str,
    row: &NetFileRow,
    tracks: Vec<Track>,
    existing: &[String],
    stamp: (i64, i64, i64),
) -> bool {
    let mut produced: HashSet<String> = HashSet::new();
    let mut new_paths: Vec<String> = Vec::new();
    let mut first_sub: Option<(usize, String)> = None;
    let mut all_in = true;
    for t in tracks {
        let sub = vgm_path::parse_vgm_path(&t.path).1;
        match db.insert_track(&t) {
            Ok(id) => {
                if let Some(n) = sub {
                    if first_sub.as_ref().is_none_or(|(m, _)| n < *m) {
                        first_sub = Some((n, id));
                    }
                }
            }
            Err(_) => {
                all_in = false;
                continue;
            }
        }
        if !existing.contains(&t.path) {
            new_paths.push(t.path.clone());
        }
        produced.insert(t.path);
    }
    apply_tombstones(db, source_id, row, &new_paths);
    if !all_in {
        return false;
    }
    // A names-only row replaced by subsongs keeps its playlist places.
    if !produced.contains(&row.path) && existing.contains(&row.path) {
        if let (Some((_, to)), Ok(Some(from))) = (&first_sub, db.track_id_by_path(&row.path)) {
            let _ = db.move_playlist_rows(&from, to);
        }
    }
    // Vanished rows go before the stamp: removing forgets the file's stamp.
    let vanished: Vec<String> = existing.iter().filter(|p| !produced.contains(*p)).cloned().collect();
    if !vanished.is_empty() {
        let _ = db.remove_tracks_by_paths(&vanished);
    }
    let _ = db.set_scan_stamp(&row.path, stamp.0, stamp.1, stamp.2);
    let _ = db.set_net_file_probe(&row.path, false, None);
    true
}

/// Probe-on-play: `track_path`'s whole file set is in the mirror (it was
/// played or pinned); read its tags and durations from the cached copy and
/// make them the file's rows. Skipped when the file is already described at
/// its listed size, or failed before at that size. Returns whether rows changed.
pub fn probe_played(db: &Database, cache: &NetCache, track_path: &str, opts: &ProbeOpts) -> bool {
    let base = vgm_path::parse_vgm_path(track_path).0.to_string();
    let Ok(Some(row)) = db.net_file(&base) else { return false };
    if row.role != "track" {
        return false;
    }
    let Ok(Some(src)) = db.net_source(&row.source_id) else { return false };
    if db.scan_stamp(&row.path).ok().flatten().is_some_and(|s| s.0 == row.size) {
        return false;
    }
    let failed_key = row.size.to_string();
    if row.probe_failed_stamp.as_deref() == Some(failed_key.as_str()) {
        return false;
    }
    let Some(lease) = cache.lease_cached_set(&row.path) else { return false };
    let result = crate::probe_with(Path::new(&row.path), PROBE_TIMEOUT, opts);
    drop(lease);
    let values = match result {
        Ok(v) if !v.is_empty() => v,
        Ok(_) | Err(_) => {
            log::info!("net: probe of {} failed", row.path);
            let _ = db.set_net_file_probe(&row.path, false, Some(&failed_key));
            return false;
        }
    };
    let remote = row.remote_path.as_deref().unwrap_or_default();
    let mirror = Path::new(&row.path);
    let mirror_name = mirror.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let names = Names {
        source_id: src.id.clone(),
        source_name: src.name.clone(),
        mirror_parent: mirror
            .parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        remote_parent: remote_parent_name(remote, &src.name),
        mirror_stem: stem_of(&mirror_name).to_string(),
        remote_stem: stem_of(name_of(remote)).to_string(),
    };
    let mut tracks: Vec<Track> = Vec::new();
    for v in values {
        let Ok(mut t) = serde_json::from_value::<Track>(v) else { return false };
        names.fix(&mut t);
        t.file_size = row.size;
        if let Some(m) = row.mtime {
            t.modified_at = m;
        }
        tracks.push(t);
    }
    let existing = db.track_paths_for_file(&row.path).unwrap_or_default();
    let stamp = (row.size, row.mtime.unwrap_or(0), flavor_of(opts));
    if db.begin().is_err() {
        return false;
    }
    let ok = replace_file_rows(db, &src.id, &row, tracks, &existing, stamp);
    let _ = db.commit();
    if ok {
        log::info!("net: probed {} after it was downloaded", row.path);
    }
    ok
}

/// Remove `dir` and its subfolders bottom-up, as far as they are empty.
pub(crate) fn remove_empty_dirs(dir: &Path) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                remove_empty_dirs(&e.path());
            }
        }
    }
    let _ = std::fs::remove_dir(dir);
}

