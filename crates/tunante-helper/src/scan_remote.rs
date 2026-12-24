//! Indexing a network source: list the remote tree into `net_dirs` and
//! `net_files`, give single-track files a stub row at once, then probe files
//! through the mirror in the background. See `docs/network-folder-plan.md` §3.
//!
//! Nothing here ever deletes on a doubtful listing: a folder that failed to
//! list keeps its rows, and a folder that lists empty or vanished while it
//! had tracks is held until the user confirms ([`confirm_remove_dirs`]).

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

use tunante_core::db::models::Track;
use tunante_core::db::net::{NetDirRow, NetFileRow};
use tunante_core::db::Database;
use tunante_core::vgm_path;
use tunante_net::backend::{join, parent};
use tunante_net::cache::{NetCache, Priority};
use tunante_net::companions::{self, Family};
use tunante_net::{mirror, NetError, RemoteFs, Validator};

use crate::scan::{flavor_with_sidecar, PROBE_TIMEOUT};
use crate::ProbeOpts;

/// Prefix of the error returned when the source root lists nothing while it
/// had tracks. Nothing is removed until [`confirm_remove_dirs`] with `""`.
pub const EMPTY_ROOT: &str = "remote folder lists nothing";

/// Plain files above this get a sparse probe copy instead of a download.
const SPARSE_MIN: u64 = 4 * 1024 * 1024;
/// A vgmstream container's header lives at the front (and a few formats keep
/// tables at the end): this much of each is what its probe reads.
const VGM_HEAD: u64 = 2 * 1024 * 1024;
const VGM_TAIL: u64 = 512 * 1024;
const HEAD: u64 = 512 * 1024;
const TAIL: u64 = 256 * 1024;
/// Ceiling for a head extended to a huge ID3v2 tag or FLAC picture block.
const HEAD_MAX: u64 = 32 * 1024 * 1024;
/// Transfers at once, as the cache allows per source.
const PROBE_WORKERS: usize = 2;
/// Keep indexing downloads only while the cache stays under this share of the cap.
const KEEP_BELOW: f64 = 0.8;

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
    pub probed: usize,
    pub probe_failed: usize,
    pub removed_tracks: usize,
    pub cancelled: bool,
}

/// Index one source. `on_progress(done, total)` counts directories while
/// listing, then files while probing.
pub fn scan_remote(
    db: &Database,
    cache: &NetCache,
    source_id: &str,
    opts: &ProbeOpts,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(u32, u32),
) -> Result<ScanSummary, String> {
    cache.set_indexing(source_id, 0, 0);
    let result = run(db, cache, source_id, opts, cancel, &mut on_progress);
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

/// Bounded write transactions: 200 rows or 250 ms, so neither the UI's
/// connection nor the cache's (5 s busy timeout) waits long on this one.
struct Batch<'a> {
    db: &'a Database,
    open: bool,
    rows: usize,
    started: Instant,
}

impl<'a> Batch<'a> {
    fn new(db: &'a Database) -> Self {
        Batch { db, open: false, rows: 0, started: Instant::now() }
    }

    fn write(&mut self) {
        if !self.open {
            self.open = self.db.begin().is_ok();
            self.rows = 0;
            self.started = Instant::now();
        }
        self.rows += 1;
    }

    /// Short transactions only: the UI's own connection writes too (the
    /// session, settings), and SQLite makes it sleep while one is open.
    fn maybe_commit(&mut self) {
        if self.open && (self.rows >= 100 || self.started.elapsed() > Duration::from_millis(50)) {
            self.commit();
        }
    }

    fn commit(&mut self) {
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
fn abs(root: &Path, rel: &str) -> PathBuf {
    rel.split('/').filter(|c| !c.is_empty()).fold(root.to_path_buf(), |p, c| p.join(c))
}

fn name_of(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

/// Whether `rel` lies in `dir` or below it ("" is the root).
fn in_subtree(rel: &str, dir: &str) -> bool {
    dir.is_empty() || rel.len() > dir.len() && rel.starts_with(dir) && rel.as_bytes()[dir.len()] == b'/'
}

fn is_blocked(rel: &str, blocked: &[String]) -> bool {
    blocked.iter().any(|b| in_subtree(rel, b))
}

fn ext_of(name: &str) -> String {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default()
}

fn stem_of(name: &str) -> &str {
    match name.rfind('.') {
        Some(i) if i > 0 => &name[..i],
        _ => name,
    }
}

fn write_tombstones(db: &Database, source_id: &str, row: &NetFileRow) {
    let Some(remote) = &row.remote_path else { return };
    let name = name_of(remote);
    for (path, rating) in db.rated_rows_for_file(&row.path).unwrap_or_default() {
        let sub = vgm_path::parse_vgm_path(&path).1.map(|n| n as i64);
        let _ = db.add_rating_tombstone(source_id, name, sub, row.size, row.etag.as_deref(), rating);
    }
}

/// Give back kept ratings to rows that did not exist before.
fn apply_tombstones(db: &Database, source_id: &str, row: &NetFileRow, new_paths: &[String]) {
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

/// The remote stamp (§3.2): size, the newest mtime of the file and the listed
/// companions its probe reads, and the flavor with the sidecar question
/// answered from the listing. Returns the stamp and its key for
/// `probe_failed_stamp`.
fn remote_stamp(row: &NetFileRow, siblings: &HashMap<String, &NetFileRow>, opts: &ProbeOpts) -> ((i64, i64, i64), String) {
    let remote = row.remote_path.as_deref().unwrap_or_default();
    let name = name_of(remote);
    let stem = stem_of(name);
    let ext = ext_of(name);
    let m3u = [format!("{stem}.m3u"), format!("{name}.m3u")];
    let has_sidecar = m3u.iter().any(|n| siblings.contains_key(n));
    let mut parts: Vec<&NetFileRow> = vec![row];
    parts.extend(m3u.iter().filter_map(|n| siblings.get(n).copied()));
    let mut ci_wanted = vec![format!("{name}.txth"), format!(".{ext}.txth"), ".txth".to_string()];
    match ext.as_str() {
        "acb" => ci_wanted.push(format!("{stem}.awb")),
        "awb" => ci_wanted.push(format!("{stem}.acb")),
        _ => {}
    }
    for w in &ci_wanted {
        if let Some((_, r)) = siblings.iter().find(|(n, _)| n.eq_ignore_ascii_case(w)) {
            parts.push(r);
        }
    }
    let mtime = match parts.iter().filter_map(|r| r.mtime).max() {
        Some(m) => m,
        None => {
            // No mtimes at all: a hash of the etags stands in.
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            for r in &parts {
                for b in r.etag.as_deref().unwrap_or("").bytes().chain(std::iter::once(0)) {
                    h ^= b as u64;
                    h = h.wrapping_mul(0x100_0000_01b3);
                }
            }
            h as i64
        }
    };
    let flavor = flavor_with_sidecar(opts, has_sidecar);
    let stamp = (row.size, mtime, flavor);
    (stamp, format!("{}:{}:{}", stamp.0, stamp.1, stamp.2))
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

fn remote_parent_name(remote: &str, source_name: &str) -> String {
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
    opts: &ProbeOpts,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(u32, u32),
) -> Result<ScanSummary, String> {
    let src = db
        .net_source(source_id)
        .map_err(|e| e.to_string())?
        .ok_or("unknown network source")?;
    let fs = cache.fs(source_id).map_err(|e| e.to_string())?;
    let mut summary = ScanSummary::default();
    log::info!("net scan: {}: listing starts", src.name);
    let blocked = list_tree(db, cache, &*fs, &src, cancel, on_progress, &mut summary)?;
    log::info!(
        "net scan: {}: listing ends: {} folders listed, {} failed, {} held, {} files",
        src.name, summary.dirs_listed, summary.failed_dirs.len(), summary.held_dirs.len(), summary.files_listed
    );
    if summary.cancelled {
        return Ok(summary);
    }
    cache.reload_index(source_id);
    art_pass(db, cache, source_id, cancel);
    probe_pass(db, cache, &*fs, &src, opts, cancel, &blocked, on_progress, &mut summary);
    Ok(summary)
}

/// §3.3: fetch each folder's chosen image, up to 5 MB, only while the cache
/// is under 80 % of its cap, and never again once it was evicted (the grid
/// asks for it then). `last_used_at` marks "fetched once".
fn art_pass(db: &Database, cache: &NetCache, source_id: &str, cancel: &AtomicBool) {
    const ART_MAX: i64 = 5 * 1024 * 1024;
    let rows = db.net_files(source_id).unwrap_or_default();
    for row in rows.iter().filter(|r| r.role == "art" && !r.cached && r.last_used_at.is_none() && r.size <= ART_MAX) {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let cap = cache.cap_bytes();
        if cap > 0 && cache.usage().0 >= cap / 10 * 8 {
            return;
        }
        if cache.fetch_file_blocking(&row.path, tunante_net::cache::Priority::Index, cancel).is_ok() {
            let _ = db.touch_net_files(std::slice::from_ref(&row.path));
        }
    }
    cache.reload_index(source_id);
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

            // Tier 1: a stub for single-track formats with no row yet.
            let ext = ext_of(name);
            if role == "track"
                && vgm_path::is_single_track_extension(&ext)
                && db.track_paths_for_file(&path).map(|v| v.is_empty()).unwrap_or(false)
            {
                let stem = stem_of(name);
                let (title, track_number) = if vgm_path::parses_title_from_name(&ext) {
                    vgm_path::title_and_track_from_stem(stem)
                } else {
                    (stem.to_string(), None)
                };
                let stub = Track {
                    id: uuid::Uuid::new_v4().to_string(),
                    path: path.clone(),
                    title,
                    album: remote_parent_name(&e.path, &src.name),
                    track_number,
                    duration_ms: 0,
                    codec: vgm_path::codec_from_extension(Path::new(name)),
                    file_size: e.size as i64,
                    modified_at: e.mtime.unwrap_or(0),
                    ..Default::default()
                };
                batch.write();
                if db.insert_track(&stub).is_ok() {
                    summary.stubs_added += 1;
                    apply_tombstones(db, source_id, &row, &[path.clone()]);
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

/// Remove `dir` and its subfolders bottom-up, as far as they are empty.
fn remove_empty_dirs(dir: &Path) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                remove_empty_dirs(&e.path());
            }
        }
    }
    let _ = std::fs::remove_dir(dir);
}

// ------------------------------------------------------------------ tier 2

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sparse {
    /// Download the file set and probe it.
    No,
    /// A big plain file: head (tags) + tail, keeps its stub on failure.
    Plain,
    /// A big stand-alone vgmstream container: head + tail; on failure the
    /// whole file is fetched right away, since these formats have no stub.
    Vgm,
}

struct ProbeJob {
    row: NetFileRow,
    stamp: (i64, i64, i64),
    key: String,
    sparse: Sparse,
}

enum Outcome {
    Probed(Vec<serde_json::Value>),
    ProbeFailed(String),
    /// The sparse copy told nothing useful: keep the stub, probe when cached.
    NeedsFull,
    Fetch(NetError),
}

#[allow(clippy::too_many_arguments)]
/// The probe pass's listing, as the companion rules see it.
struct ByDir<'a, 'b>(&'a HashMap<String, HashMap<String, &'b NetFileRow>>);

impl companions::Listing for ByDir<'_, '_> {
    fn exists(&self, rel: &str) -> bool {
        self.0.get(parent(rel)).is_some_and(|d| d.contains_key(name_of(rel)))
    }
    fn files_in(&self, dir: &str) -> Vec<String> {
        self.0.get(dir).map(|d| d.keys().cloned().collect()).unwrap_or_default()
    }
    fn dir_total_size(&self, dir: &str) -> u64 {
        self.0.get(dir).map(|d| d.values().map(|r| r.size.max(0) as u64).sum()).unwrap_or(0)
    }
}

fn probe_pass(
    db: &Database,
    cache: &NetCache,
    fs: &dyn RemoteFs,
    src: &tunante_core::db::net::NetSourceRow,
    opts: &ProbeOpts,
    cancel: &AtomicBool,
    blocked: &[String],
    on_progress: &mut dyn FnMut(u32, u32),
    summary: &mut ScanSummary,
) {
    let source_id = src.id.as_str();
    let rows = db.net_files(source_id).unwrap_or_default();
    let mut by_dir: HashMap<String, HashMap<String, &NetFileRow>> = HashMap::new();
    for r in &rows {
        if let Some(remote) = &r.remote_path {
            by_dir
                .entry(parent(remote).to_string())
                .or_default()
                .insert(name_of(remote).to_string(), r);
        }
    }
    let was_cached: HashMap<String, bool> = rows.iter().map(|r| (r.path.clone(), r.cached)).collect();
    let listing = ByDir(&by_dir);

    let mut jobs: Vec<ProbeJob> = Vec::new();
    let (mut n_blocked, mut n_stamped, mut n_failed_before) = (0usize, 0usize, 0usize);
    for r in &rows {
        let Some(remote) = &r.remote_path else { continue };
        if r.role != "track" {
            continue;
        }
        if is_blocked(remote, blocked) {
            n_blocked += 1;
            continue;
        }
        let siblings = &by_dir[parent(remote)];
        let (stamp, key) = remote_stamp(r, siblings, opts);
        let stamped = db.scan_stamp(&r.path).ok().flatten() == Some(stamp);
        if stamped {
            n_stamped += 1;
            continue;
        }
        let failed_same = r.probe_failed_stamp.as_deref() == Some(key.as_str());
        if failed_same && !(r.needs_full_probe && r.cached) {
            n_failed_before += 1;
            continue;
        }
        let big = r.size as u64 > SPARSE_MIN && !r.cached;
        let sparse = match companions::family(remote) {
            Family::Plain if big => Sparse::Plain,
            // Only when nothing else is needed beside it: two-file formats,
            // TXTH/TXTM and key files are fetched whole with their set.
            Family::Vgmstream | Family::Other
                if big && companions::rule_companions(remote, &listing).is_empty() =>
            {
                Sparse::Vgm
            }
            _ => Sparse::No,
        };
        jobs.push(ProbeJob { row: r.clone(), stamp, key, sparse });
    }
    // Formats that may hold subsongs have no stub: they go first.
    jobs.sort_by_key(|j| {
        let ext = ext_of(j.row.remote_path.as_deref().unwrap_or_default());
        vgm_path::is_single_track_extension(&ext)
    });
    let total = jobs.len() as u32;
    log::info!(
        "net scan: {}: probe pass starts: {} to probe, {} already stamped, {} failed before (unchanged), {} in held folders",
        src.name, total, n_stamped, n_failed_before, n_blocked
    );
    if total == 0 {
        return;
    }
    let fetch_errors = std::sync::atomic::AtomicU32::new(0);
    let offline_in_a_row = std::sync::atomic::AtomicU32::new(0);
    cache.set_indexing(source_id, 0, total);
    on_progress(0, total);

    let queue = Mutex::new(jobs.into_iter().collect::<VecDeque<_>>());
    let stop = AtomicBool::new(false);
    let probe_root = cache.root().join(".probe");

    std::thread::scope(|scope| {
        let (tx, rx) = mpsc::channel::<(ProbeJob, Outcome)>();
        for _ in 0..PROBE_WORKERS {
            let tx = tx.clone();
            let queue = &queue;
            let stop = &stop;
            let was_cached = &was_cached;
            let probe_root = &probe_root;
            scope.spawn(move || loop {
                if stop.load(Ordering::Relaxed) || cancel.load(Ordering::Relaxed) {
                    return;
                }
                let Some(job) = queue.lock().ok().and_then(|mut q| q.pop_front()) else { return };
                let outcome = match job.sparse {
                    Sparse::No => full_probe(cache, &job.row, opts, cancel, was_cached),
                    Sparse::Plain => sparse_probe(fs, &job.row, probe_root, opts, cancel, None),
                    Sparse::Vgm => match sparse_probe(fs, &job.row, probe_root, opts, cancel, Some((VGM_HEAD, VGM_TAIL))) {
                        Outcome::NeedsFull => full_probe(cache, &job.row, opts, cancel, was_cached),
                        other => other,
                    },
                };
                if tx.send((job, outcome)).is_err() {
                    return;
                }
            });
        }
        drop(tx);

        // Bounded transactions also while waiting: the workers' fetches write
        // through the cache's own connection.
        let mut batch = Batch::new(db);
        let mut done = 0u32;
        loop {
            let (job, outcome) = match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(r) => r,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    batch.commit();
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            done += 1;
            match outcome {
                Outcome::Probed(values) => {
                    apply_probe(db, &mut batch, src, &job, values, summary);
                }
                Outcome::ProbeFailed(e) => {
                    log::info!("net scan: probe {}: {e}", job.row.path);
                    batch.write();
                    let _ = db.set_net_file_probe(&job.row.path, false, Some(&job.key));
                    summary.probe_failed += 1;
                }
                Outcome::NeedsFull => {
                    batch.write();
                    let _ = db.set_net_file_probe(&job.row.path, true, Some(&job.key));
                }
                Outcome::Fetch(NetError::Cancelled) => {}
                Outcome::Fetch(e) => {
                    // Skipped, not stamped: the next refresh tries it again.
                    fetch_errors.fetch_add(1, Ordering::Relaxed);
                    log::warn!("net scan: fetching {} failed, skipped: {e}", job.row.path);
                    let needs_user = matches!(
                        e,
                        NetError::Auth | NetError::HostKeyMismatch { .. } | NetError::HostKeyUnknown { .. } | NetError::Tls { .. }
                    );
                    let offline = matches!(e, NetError::Offline(_));
                    let run = if offline { offline_in_a_row.fetch_add(1, Ordering::Relaxed) + 1 } else { 0 };
                    if !offline {
                        offline_in_a_row.store(0, Ordering::Relaxed);
                    }
                    if needs_user || run >= 10 {
                        log::warn!("net scan: {}: probe pass stops: {e}", src.name);
                        stop.store(true, Ordering::Relaxed);
                    }
                }
            }
            batch.maybe_commit();
            cache.set_indexing(source_id, done, total);
            on_progress(done, total);
        }
        batch.commit();
    });
    if cancel.load(Ordering::Relaxed) {
        summary.cancelled = true;
    }
    log::info!(
        "net scan: {}: probe pass ends: {} probed, {} probe failures, {} fetch errors skipped{}{}",
        src.name,
        summary.probed,
        summary.probe_failed,
        fetch_errors.load(Ordering::Relaxed),
        if stop.load(Ordering::Relaxed) { ", stopped early" } else { "" },
        if summary.cancelled { ", cancelled" } else { "" },
    );
}

fn apply_probe(
    db: &Database,
    batch: &mut Batch,
    src: &tunante_core::db::net::NetSourceRow,
    job: &ProbeJob,
    values: Vec<serde_json::Value>,
    summary: &mut ScanSummary,
) {
    let row = &job.row;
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
        match serde_json::from_value::<Track>(v) {
            Ok(t) => tracks.push(t),
            Err(_) => {
                summary.probe_failed += 1;
                return;
            }
        }
    }
    if tracks.is_empty() {
        batch.write();
        let _ = db.set_net_file_probe(&row.path, false, Some(&job.key));
        summary.probe_failed += 1;
        return;
    }
    let existing: HashSet<String> = db.track_paths_for_file(&row.path).unwrap_or_default().into_iter().collect();
    let mut produced: HashSet<String> = HashSet::new();
    let mut new_paths: Vec<String> = Vec::new();
    let mut all_in = true;
    batch.write();
    for mut t in tracks {
        // Sparse copies were probed elsewhere; the mirror path is the key.
        t.path = match vgm_path::parse_vgm_path(&t.path).1 {
            Some(n) => vgm_path::build_vgm_path(&row.path, n),
            None => row.path.clone(),
        };
        names.fix(&mut t);
        t.file_size = row.size;
        if let Some(m) = row.mtime {
            t.modified_at = m;
        }
        if db.insert_track(&t).is_err() {
            all_in = false;
            continue;
        }
        batch.rows += 1;
        if !existing.contains(&t.path) {
            new_paths.push(t.path.clone());
        }
        produced.insert(t.path);
    }
    apply_tombstones(db, &src.id, row, &new_paths);
    if !all_in {
        return;
    }
    // Vanished subsongs go before the stamp: removing forgets the file's stamp.
    let vanished: Vec<String> = existing.into_iter().filter(|p| !produced.contains(p)).collect();
    if !vanished.is_empty() {
        summary.removed_tracks += db.remove_tracks_by_paths(&vanished).unwrap_or(0);
    }
    summary.probed += 1;
    let _ = db.set_scan_stamp(&row.path, job.stamp.0, job.stamp.1, job.stamp.2);
    let _ = db.set_net_file_probe(&row.path, false, None);
}

/// Fetch the file set into the mirror and probe it there.
fn full_probe(
    cache: &NetCache,
    row: &NetFileRow,
    opts: &ProbeOpts,
    cancel: &AtomicBool,
    was_cached: &HashMap<String, bool>,
) -> Outcome {
    let first = cache.lease(vec![row.path.clone()]);
    let paths = match cache.fetch_set_blocking(&row.path, Priority::Index, cancel) {
        Ok(p) => p,
        Err(e) => return Outcome::Fetch(e),
    };
    let lease = cache.lease(paths.clone());
    drop(first);
    let result = crate::probe_with(Path::new(&row.path), PROBE_TIMEOUT, opts);
    drop(lease);

    // Indexing keeps what it downloaded only while the cache has room.
    let cap = cache.cap_bytes();
    if cap > 0 && (cache.usage().0 as f64) > cap as f64 * KEEP_BELOW {
        for p in &paths {
            if was_cached.get(p).copied().unwrap_or(false) {
                continue;
            }
            let pinned = cache.db().net_file(p).ok().flatten().is_some_and(|f| f.pinned);
            if !pinned {
                cache.invalidate(p);
            }
        }
    }
    match result {
        Ok(v) => Outcome::Probed(v),
        Err(e) => Outcome::ProbeFailed(e),
    }
}

/// §3.2: a big plain file probed from a sparse copy holding its head and
/// tail, at its real size, under its mirror name and parent folder name.
/// `fixed`: (head, tail) to read as is; `None` sizes the head from the tag
/// headers (plain files).
fn sparse_probe(
    fs: &dyn RemoteFs,
    row: &NetFileRow,
    probe_root: &Path,
    opts: &ProbeOpts,
    cancel: &AtomicBool,
    fixed: Option<(u64, u64)>,
) -> Outcome {
    let remote = row.remote_path.as_deref().unwrap_or_default();
    let mirror = Path::new(&row.path);
    let (Some(name), Some(parent_name)) = (mirror.file_name(), mirror.parent().and_then(|p| p.file_name())) else {
        return Outcome::NeedsFull;
    };
    let dir = probe_root.join(uuid::Uuid::new_v4().to_string());
    let copy_dir = dir.join(parent_name);
    let copy = copy_dir.join(name);
    let outcome = (|| -> Outcome {
        if std::fs::create_dir_all(&copy_dir).is_err() {
            return Outcome::NeedsFull;
        }
        let size = row.size.max(0) as u64;
        let expect = Validator { size, mtime: row.mtime, etag: row.etag.clone() };
        let mut progress = |_: u64| {
            if cancel.load(Ordering::Relaxed) {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        };
        let mut head: Vec<u8> = Vec::new();
        let (head_len, tail_len) = fixed.unwrap_or((HEAD, TAIL));
        let mut want = head_len.min(size);
        while (head.len() as u64) < want {
            let start = head.len() as u64;
            if let Err(e) = fs.read(remote, Some(start..want), Some(&expect), &mut head, &mut progress) {
                return Outcome::Fetch(e);
            }
            if head.len() as u64 == start {
                break;
            }
            if fixed.is_none() {
                want = want.max(head_needed(&head)).min(size).min(HEAD_MAX);
            }
        }
        let Ok(mut file) = File::create(&copy) else { return Outcome::NeedsFull };
        if !mark_sparse(&file) || file.set_len(size).is_err() || file.write_all(&head).is_err() {
            return Outcome::NeedsFull;
        }
        let tail_start = size.saturating_sub(tail_len).max(head.len() as u64);
        if tail_start < size {
            if file.seek(SeekFrom::Start(tail_start)).is_err() {
                return Outcome::NeedsFull;
            }
            if let Err(e) = fs.read(remote, Some(tail_start..size), Some(&expect), &mut file, &mut progress) {
                return Outcome::Fetch(e);
            }
        }
        if file.flush().is_err() {
            return Outcome::NeedsFull;
        }
        drop(file);
        match crate::probe_with(&copy, PROBE_TIMEOUT, opts) {
            Ok(v) => {
                let has_duration = v.iter().any(|t| t["duration_ms"].as_i64().unwrap_or(0) > 0);
                if has_duration {
                    Outcome::Probed(v)
                } else {
                    Outcome::NeedsFull
                }
            }
            Err(_) => Outcome::NeedsFull,
        }
    })();
    let _ = std::fs::remove_dir_all(&dir);
    outcome
}

/// How much of the head the tag readers need: a whole ID3v2 tag, then the
/// FLAC metadata blocks. Asks for 4 bytes past what it can see when a block
/// header is beyond the buffer.
fn head_needed(buf: &[u8]) -> u64 {
    let mut off = 0usize;
    if buf.len() >= 10 && &buf[..3] == b"ID3" {
        let s = &buf[6..10];
        let size = ((s[0] as usize & 0x7f) << 21)
            | ((s[1] as usize & 0x7f) << 14)
            | ((s[2] as usize & 0x7f) << 7)
            | (s[3] as usize & 0x7f);
        off = 10 + size + if buf[5] & 0x10 != 0 { 10 } else { 0 };
    }
    if buf.len() < off + 4 {
        return off as u64 + 4;
    }
    if &buf[off..off + 4] == b"fLaC" {
        let mut pos = off + 4;
        loop {
            if pos + 4 > buf.len() {
                return pos as u64 + 4;
            }
            let last = buf[pos] & 0x80 != 0;
            let len = ((buf[pos + 1] as usize) << 16) | ((buf[pos + 2] as usize) << 8) | buf[pos + 3] as usize;
            pos += 4 + len;
            if last {
                return pos as u64;
            }
        }
    }
    off as u64
}

#[cfg(windows)]
fn mark_sparse(file: &File) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    let mut returned = 0u32;
    // SAFETY: a valid open handle, no buffers, synchronous call.
    unsafe {
        DeviceIoControl(
            file.as_raw_handle() as _,
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        ) != 0
    }
}

#[cfg(not(windows))]
fn mark_sparse(_file: &File) -> bool {
    true
}
