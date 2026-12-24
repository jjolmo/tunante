//! A source whose server has an index (`.tunante-index`, see
//! [`crate::server_index`]): the index is the listing. A refresh looks for it
//! with a few cheap stat requests (the source's folder, then each parent up
//! to the server's root), compares it with the copy imported last time, and
//! only when it changed downloads that one file and builds `net_dirs`,
//! `net_files`, the mirror's folders and the tracks from it. No folder is
//! listed and no music file is read. See `docs/network-folder-plan.md` §3.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tunante_core::db::models::Track;
use tunante_core::db::net::{NetDirRow, NetFileRow, NetSourceRow};
use tunante_core::db::Database;
use tunante_core::vgm_path;
use tunante_net::backend::{join, parent};
use tunante_net::cache::NetCache;
use tunante_net::source::{parse_sftp_url, sftp_url, webdav_folder};
use tunante_net::{mirror, secrets, Kind, NetError, RemoteEntry, RemoteFs, SourceConfig};

use crate::scan_remote::{
    abs, add_stub, in_subtree, name_of, remove_empty_dirs, replace_file_rows, write_tombstones, Batch,
    HeldDir, ScanSummary, EMPTY_ROOT,
};
use crate::server_index::{INDEX_NAME, INDEX_VERSION};

/// The validator stored for a source whose last refresh found no index.
pub const NO_INDEX: &str = "none";

/// An index found for a source.
pub struct Found {
    fs: Arc<dyn RemoteFs>,
    /// Its path on `fs`.
    path: String,
    entry: RemoteEntry,
    /// "" when it sits in the source's own folder, else the server folder
    /// that holds it.
    at: String,
    /// The source's folder relative to the index's folder ("" for the same).
    sub: String,
}

impl Found {
    fn validator(&self) -> String {
        format!(
            "{}|{}|{}|{}",
            if self.at.is_empty() { "source".to_string() } else { format!("server:{}", self.at) },
            self.entry.size,
            self.entry.mtime.unwrap_or(0),
            self.entry.etag.as_deref().unwrap_or("")
        )
    }

    fn where_words(&self, src: &NetSourceRow) -> String {
        if self.at.is_empty() {
            format!("{}'s folder", src.name)
        } else {
            format!("server folder /{}", self.at)
        }
    }
}

/// A file named `path` on `fs`, if there is one. A refusal (403, a
/// permission error) counts as none; losing the server does not.
fn stat_index(fs: &dyn RemoteFs, path: &str) -> Result<Option<RemoteEntry>, NetError> {
    match fs.stat(path) {
        Ok(e) if !e.is_dir => Ok(Some(e)),
        Ok(_) | Err(NetError::NotFound) | Err(NetError::Io(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The server's root as a source of its own, and the source's folder below
/// it ('/'-separated, no slashes around). `None` when the source is the root
/// or its server part is unknown.
fn server_root(src: &NetSourceRow) -> Option<(SourceConfig, String)> {
    let mut cfg = NetCache::config_of(src);
    match cfg.kind {
        Kind::Webdav => {
            let server = src.server_url.as_deref()?;
            let rel = webdav_folder(server, &src.url)?.trim_matches('/').to_string();
            if rel.is_empty() {
                return None;
            }
            cfg.url = server.trim().to_string();
            Some((cfg, rel))
        }
        Kind::Sftp => {
            let u = parse_sftp_url(&src.url)?;
            let (root, rel) = match u.path.strip_prefix("/~") {
                Some(rest) if rest.is_empty() || rest.starts_with('/') => ("/~/", rest.trim_matches('/')),
                _ => ("/", u.path.trim_matches('/')),
            };
            if rel.is_empty() {
                return None;
            }
            if cfg.username.is_empty() {
                cfg.username = u.user.clone().unwrap_or_default();
            }
            cfg.url = sftp_url(&u.host, u.port, root);
            Some((cfg, rel.to_string()))
        }
    }
}

/// Look for the index: the source's folder first, then each parent up to
/// the server's root. A few stat requests and, for the parents, one more
/// connection; nothing is listed.
pub fn find(fs: &Arc<dyn RemoteFs>, src: &NetSourceRow) -> Result<Option<Found>, NetError> {
    if let Some(entry) = stat_index(&**fs, INDEX_NAME)? {
        return Ok(Some(Found { fs: fs.clone(), path: INDEX_NAME.into(), entry, at: String::new(), sub: String::new() }));
    }
    let Some((cfg, rel)) = server_root(src) else { return Ok(None) };
    let secret = secrets::load(&src.id);
    let server: Arc<dyn RemoteFs> = Arc::from(tunante_net::connect(&cfg, secret.as_deref())?);
    let mut dir = parent(&rel).to_string();
    loop {
        let path = join(&dir, INDEX_NAME);
        if let Some(entry) = stat_index(&*server, &path)? {
            let sub = if dir.is_empty() { rel.clone() } else { rel[dir.len() + 1..].to_string() };
            return Ok(Some(Found { fs: server, path, entry, at: dir, sub }));
        }
        if dir.is_empty() {
            return Ok(None);
        }
        dir = parent(&dir).to_string();
    }
}

/// Import `found` unless it is the copy imported last time.
pub fn import(
    db: &Database,
    cache: &NetCache,
    src: &NetSourceRow,
    found: Found,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(u32, u32),
    summary: &mut ScanSummary,
) -> Result<(), String> {
    summary.index_at = Some(found.at.clone());
    let validator = found.validator();
    let stored = db.net_source_index_validator(&src.id).ok().flatten();
    let has_rows = db.net_files(&src.id).map(|v| !v.is_empty()).unwrap_or(false);
    if stored.as_deref() == Some(validator.as_str()) && has_rows {
        summary.index_unchanged = true;
        log::info!("net index: {}: index in the {} unchanged, nothing to do", src.name, found.where_words(src));
        return Ok(());
    }
    log::info!(
        "net index: {}: index found in the {} ({} bytes), downloading it",
        src.name,
        found.where_words(src),
        found.entry.size
    );
    let dir = cache.root().join(".index");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let file = dir.join(format!("{}.db", uuid::Uuid::new_v4()));
    let result = (|| -> Result<(), String> {
        {
            let mut out = std::io::BufWriter::new(std::fs::File::create(&file).map_err(|e| e.to_string())?);
            let mut progress = |_: u64| {
                if cancel.load(Ordering::Relaxed) {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            };
            found
                .fs
                .read(&found.path, None, Some(&found.entry.validator()), &mut out, &mut progress)
                .map_err(|e| e.to_string())?;
            std::io::Write::flush(&mut out).map_err(|e| e.to_string())?;
        }
        let idx = Database::new(&file).map_err(|e| e.to_string())?;
        let version = idx.get_setting("index.version").ok().flatten().unwrap_or_default();
        if version != INDEX_VERSION || !idx.has_index_files() {
            return Err(format!("the server index is version {version:?}; this Tunante reads {INDEX_VERSION}"));
        }
        let root = idx
            .get_setting("index.root")
            .ok()
            .flatten()
            .ok_or("the server index does not say its folder")?;
        apply(db, cache, src, &idx, root.trim_end_matches('/'), &found.sub, cancel, on_progress, summary)
    })();
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut p = file.as_os_str().to_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(p));
    }
    if result.is_ok() && !summary.cancelled {
        let _ = db.set_net_source_index_validator(&src.id, Some(&validator));
    }
    result
}

/// Whether any component of a relative path is a dot-name.
fn hidden(rel: &str) -> bool {
    rel.split('/').any(|c| c.starts_with('.'))
}

#[allow(clippy::too_many_arguments)]
fn apply(
    db: &Database,
    cache: &NetCache,
    src: &NetSourceRow,
    idx: &Database,
    root: &str,
    sub: &str,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(u32, u32),
    summary: &mut ScanSummary,
) -> Result<(), String> {
    let source_id = src.id.as_str();
    let mirror_root = PathBuf::from(&src.mirror_root);
    let src_abs = if sub.is_empty() { root.to_string() } else { format!("{root}/{sub}") };
    let strip_sub = |p: &str| -> Option<String> {
        if sub.is_empty() {
            Some(p.to_string())
        } else {
            p.strip_prefix(sub).and_then(|r| r.strip_prefix('/')).map(str::to_string)
        }
    };
    let src_prefix = format!("{src_abs}/");

    // The index, re-based on the source's folder.
    let files: Vec<(String, i64)> = idx
        .index_files_under(sub)
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter_map(|(p, size)| Some((strip_sub(&p)?, size)))
        .filter(|(r, _)| !r.is_empty() && !hidden(r))
        .collect();
    let mut idx_tracks: HashMap<String, Vec<Track>> = HashMap::new();
    for t in idx.tracks_under_unfiltered(&src_abs).map_err(|e| e.to_string())? {
        let Some(rel) = vgm_path::parse_vgm_path(&t.path).0.strip_prefix(&src_prefix) else { continue };
        idx_tracks.entry(rel.to_string()).or_default().push(t);
    }
    let idx_stamps: HashMap<String, (i64, i64, i64)> = idx
        .scan_stamps_under(&src_abs)
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter_map(|(p, s)| Some((p.strip_prefix(&src_prefix)?.to_string(), s)))
        .collect();

    // What the library has now.
    let old_files: HashMap<String, NetFileRow> = db
        .net_files(source_id)
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter_map(|r| Some((r.remote_path.clone()?, r)))
        .collect();
    let old_dirs: HashMap<String, NetDirRow> = db
        .net_dirs(source_id)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|d| (d.remote_dir.clone(), d))
        .collect();
    let track_files_under = |dir: &str| {
        old_files
            .iter()
            .filter(|(r, row)| row.role == "track" && in_subtree(r, dir))
            .count()
    };
    let mut existing: HashMap<String, Vec<String>> = HashMap::new();
    for p in db.get_track_paths_under(&src.mirror_root).map_err(|e| e.to_string())? {
        existing.entry(vgm_path::parse_vgm_path(&p).0.to_string()).or_default().push(p);
    }

    if files.is_empty() && old_files.values().any(|r| r.role == "track") {
        let n = track_files_under("");
        summary.held_dirs.push(HeldDir { remote_dir: String::new(), track_files: n, vanished: false });
        return Err(format!("{EMPTY_ROOT}; {n} track files kept"));
    }

    // Folders, parents first, and each entry's mirror name.
    let mut dirs: BTreeSet<String> = BTreeSet::new();
    dirs.insert(String::new());
    let mut children: HashMap<String, Vec<String>> = HashMap::new();
    let mut dir_size: HashMap<String, i64> = HashMap::new();
    for (rel, size) in &files {
        let mut d = parent(rel).to_string();
        *dir_size.entry(d.clone()).or_default() += *size;
        children.entry(d.clone()).or_default().push(name_of(rel).to_string());
        while !d.is_empty() && dirs.insert(d.clone()) {
            let up = parent(&d).to_string();
            children.entry(up.clone()).or_default().push(name_of(&d).to_string());
            d = up;
        }
    }
    let mut ordered: Vec<&String> = dirs.iter().collect();
    ordered.sort_by_key(|d| (if d.is_empty() { 0 } else { d.matches('/').count() + 1 }, d.as_str()));
    let mut old_by_dir: HashMap<&str, Vec<&String>> = HashMap::new();
    for r in old_files.keys() {
        old_by_dir.entry(parent(r)).or_default().push(r);
    }
    let mut old_dirs_by_parent: HashMap<&str, Vec<&String>> = HashMap::new();
    for d in old_dirs.keys().filter(|d| !d.is_empty()) {
        old_dirs_by_parent.entry(parent(d)).or_default().push(d);
    }
    let mut mirror_dir: HashMap<String, String> = HashMap::new();
    mirror_dir.insert(String::new(), String::new());
    let mut mirror_file: HashMap<String, String> = HashMap::new();
    let mut art_of: HashMap<String, Option<String>> = HashMap::new();
    let mut classifier_dirty = false;
    for d in &ordered {
        let d = d.as_str();
        let here = mirror_dir.get(d).cloned().unwrap_or_default();
        let mut names = children.remove(d).unwrap_or_default();
        names.sort();
        names.dedup();
        let mut known: HashMap<String, String> = HashMap::new();
        for r in old_by_dir.get(d).into_iter().flatten() {
            if let Some(m) = Path::new(&old_files[*r].path).file_name() {
                known.insert(name_of(r).to_string(), m.to_string_lossy().into_owned());
            }
        }
        for od in old_dirs_by_parent.get(d).into_iter().flatten() {
            known.insert(name_of(od).to_string(), name_of(&old_dirs[*od].mirror_dir).to_string());
        }
        let assigned = mirror::assign_names(&names, &known);
        let mut file_names: Vec<String> = Vec::new();
        for n in &names {
            let rel = join(d, n);
            let m = assigned.get(n).cloned().unwrap_or_else(|| mirror::legal_name(n));
            if dirs.contains(&rel) {
                let md = match old_dirs.get(&rel) {
                    Some(od) => od.mirror_dir.clone(),
                    None => {
                        if mirror::is_renamed(n, &m) {
                            classifier_dirty = true;
                        }
                        join(&here, &m)
                    }
                };
                mirror_dir.insert(rel, md);
            } else {
                mirror_file.insert(rel, abs(&mirror_root, &join(&here, &m)).to_string_lossy().into_owned());
                file_names.push(n.clone());
            }
        }
        art_of.insert(d.to_string(), tunante_art::folder::pick_folder_image(&file_names));
    }
    for md in mirror_dir.values() {
        let _ = std::fs::create_dir_all(abs(&mirror_root, md));
    }

    // Folders gone from the index: held if they had tracks.
    let mut blocked: Vec<String> = Vec::new();
    let mut forgotten_dirs: Vec<PathBuf> = Vec::new();
    let mut batch = Batch::with_limits(db, 2000, Duration::from_millis(500));
    for (d, row) in &old_dirs {
        if d.is_empty() || dirs.contains(d) || !dirs.contains(parent(d)) {
            continue;
        }
        if track_files_under(d) > 0 {
            batch.write();
            let mut row = row.clone();
            row.empty_listings += 1;
            let _ = db.upsert_net_dir(&row);
            summary.held_dirs.push(HeldDir { remote_dir: d.clone(), track_files: track_files_under(d), vanished: true });
            blocked.push(d.clone());
        } else {
            batch.write();
            let _ = db.delete_net_dir_subtree(source_id, d);
            forgotten_dirs.push(abs(&mirror_root, &row.mirror_dir));
            classifier_dirty = true;
        }
    }

    let total = files.len() as u32;
    let mut invalidate: Vec<String> = Vec::new();
    let (mut missing, mut unchanged) = (0usize, 0usize);
    for (done, (rel, size)) in files.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            summary.cancelled = true;
            break;
        }
        if done % 500 == 0 {
            cache.set_indexing(source_id, done as u32, total);
            on_progress(done as u32, total);
        }
        summary.files_listed += 1;
        let Some(path) = mirror_file.get(rel).cloned() else { continue };
        let name = name_of(rel);
        let dir = parent(rel);
        let role = if vgm_path::is_audio_file(Path::new(name)) {
            "track"
        } else if art_of.get(dir).and_then(|a| a.as_deref()) == Some(name) {
            "art"
        } else {
            "other"
        };
        if let Some(o) = old_files.get(rel) {
            if o.size != *size && o.cached {
                invalidate.push(o.path.clone());
            }
        }
        let row = NetFileRow {
            path: path.clone(),
            source_id: source_id.to_string(),
            remote_path: Some(rel.clone()),
            size: *size,
            role: role.to_string(),
            ..Default::default()
        };
        batch.write();
        if let Err(e) = db.upsert_net_file_listing(&row) {
            log::warn!("net index: {rel}: {e}");
            continue;
        }
        if role != "track" {
            batch.maybe_commit();
            continue;
        }
        let before = existing.get(&path).cloned().unwrap_or_default();
        let described = match (idx_tracks.get(rel), idx_stamps.get(rel)) {
            (Some(rows), Some(st)) if !rows.is_empty() && st.0 == *size => Some((rows, *st)),
            (Some(rows), Some(_)) if !rows.is_empty() => {
                summary.index_stale += 1;
                None
            }
            _ => {
                missing += 1;
                None
            }
        };
        match described {
            Some((rows, st)) => {
                summary.index_matched += 1;
                let stamp = (*size, st.1, st.2);
                if !before.is_empty() && db.scan_stamp(&path).ok().flatten() == Some(stamp) {
                    unchanged += 1;
                } else {
                    let tracks: Vec<Track> = rows
                        .iter()
                        .map(|t| {
                            let mut t = t.clone();
                            t.path = match vgm_path::parse_vgm_path(&t.path).1 {
                                Some(n) => vgm_path::build_vgm_path(&path, n),
                                None => path.clone(),
                            };
                            t.id = uuid::Uuid::new_v4().to_string();
                            t.rating = 0;
                            t.file_size = *size;
                            t
                        })
                        .collect();
                    batch.rows += tracks.len();
                    replace_file_rows(db, source_id, &row, tracks, &before, stamp);
                }
            }
            None => {
                if before.is_empty() && add_stub(db, src, &row) {
                    summary.stubs_added += 1;
                }
            }
        }
        batch.maybe_commit();
    }

    if !summary.cancelled {
        // Files gone from the index, outside held folders.
        let listed: HashSet<&str> = files.iter().map(|(r, _)| r.as_str()).collect();
        for (r, row) in &old_files {
            if listed.contains(r.as_str()) || row.role == "local_art" || blocked.iter().any(|b| in_subtree(r, b)) {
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
        for d in &dirs {
            let old = old_dirs.get(d);
            batch.write();
            let _ = db.upsert_net_dir(&NetDirRow {
                source_id: source_id.to_string(),
                remote_dir: d.clone(),
                mirror_dir: mirror_dir.get(d).cloned().unwrap_or_default(),
                etag: None,
                total_size: dir_size.get(d).copied().unwrap_or(0),
                whole_dir: old.is_some_and(|o| o.whole_dir),
                empty_listings: 0,
            });
            batch.maybe_commit();
        }
    }
    batch.commit();
    drop(batch);
    summary.dirs_listed = dirs.len();

    if classifier_dirty {
        let _ = db.invalidate_classifier_everywhere();
    }
    for p in &invalidate {
        cache.invalidate(p);
    }
    for d in &forgotten_dirs {
        remove_empty_dirs(d);
    }
    log::info!(
        "net index: {}: imported {} files in {} folders: {} track files from the index ({} unchanged), \
         {} stale (another size on the server), {} not probed on the server, {} names-only rows added, \
         {} tracks removed, {} folders held{}",
        src.name,
        summary.files_listed,
        summary.dirs_listed,
        summary.index_matched,
        unchanged,
        summary.index_stale,
        missing,
        summary.stubs_added,
        summary.removed_tracks,
        summary.held_dirs.len(),
        if summary.cancelled { ", cancelled" } else { "" }
    );
    Ok(())
}
