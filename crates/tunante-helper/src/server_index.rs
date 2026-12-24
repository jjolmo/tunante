//! The server index: `tunante --index <folder>` run on the machine that has
//! the music on disk writes `<folder>/.tunante-index`, which a network source
//! imports instead of listing and probing the tree. See
//! `docs/network-folder-plan.md` §3.
//!
//! The file is an ordinary library database (tracks, scan_stamps, settings)
//! plus `index_files`, the folder's whole listing. Its settings say what it
//! is: `index.version`, `index.root` (the absolute folder the track paths
//! start with) and `index.created_at`.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use tunante_core::db::Database;
use walkdir::WalkDir;

use crate::scan::{prune_missing, scan_folder_for_index, ScanProgress};
use crate::ProbeOpts;

/// The index's file name, at the top of the indexed folder.
pub const INDEX_NAME: &str = ".tunante-index";
/// What `index.version` says; a reader refuses any other.
pub const INDEX_VERSION: &str = "1";

#[derive(Debug, Clone, Default)]
pub struct IndexSummary {
    pub files: usize,
    pub tracks: i64,
    /// Tracks written by this run's probes.
    pub added: usize,
    pub removed: usize,
    pub index_path: PathBuf,
}

/// Build or update `<folder>/.tunante-index`. Incremental: the previous
/// index is the starting point, and only files whose size, mtime or probe
/// options changed are probed again. The working copy lives outside the
/// folder; the folder only ever sees the finished file, renamed into place.
pub fn build_index(
    folder: &Path,
    cancel: &AtomicBool,
    on_progress: impl FnMut(&ScanProgress),
) -> Result<IndexSummary, String> {
    let root = std::fs::canonicalize(folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    if !root.is_dir() {
        return Err(format!("{} is not a folder", root.display()));
    }
    let root_str = root.to_string_lossy().trim_end_matches('/').to_string();
    let index_path = root.join(INDEX_NAME);
    let tmp_path = root.join(format!("{INDEX_NAME}.tmp"));

    let work_dir = work_dir();
    std::fs::create_dir_all(&work_dir).map_err(|e| format!("{}: {e}", work_dir.display()))?;
    let work = work_dir.join(format!("index-{}.db", std::process::id()));
    remove_db_files(&work);
    if index_path.is_file() {
        if let Err(e) = std::fs::copy(&index_path, &work) {
            log::warn!("index: starting over, the old index could not be copied: {e}");
        }
    }

    let result = (|| -> Result<IndexSummary, String> {
        let mut db = Database::new(&work).map_err(|e| e.to_string())?;
        let old_root = db.get_setting("index.root").ok().flatten();
        if old_root.as_deref().is_some_and(|r| r != root_str) {
            // Moved folder: paths inside would all be wrong.
            drop(db);
            remove_db_files(&work);
            db = Database::new(&work).map_err(|e| e.to_string())?;
        }
        // The root as a monitored folder: what classification goes by.
        let mut registered = false;
        for f in db.get_monitored_folders().map_err(|e| e.to_string())? {
            if f.path == root_str {
                registered = true;
            } else {
                let _ = db.remove_monitored_folder(&f.id);
            }
        }
        if !registered {
            db.add_monitored_folder("index-root", &root_str).map_err(|e| e.to_string())?;
        }
        db.ensure_index_files().map_err(|e| e.to_string())?;

        let opts = ProbeOpts { fast: true, ..Default::default() };
        let added = scan_folder_for_index(&db, &root, &opts, cancel, on_progress)?;
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let removed = prune_missing(&db, &root)?;

        let files = listing(&root);
        db.begin().map_err(|e| e.to_string())?;
        let written = db.replace_index_files(&files);
        let _ = db.commit();
        written.map_err(|e| e.to_string())?;
        db.set_setting("index.version", INDEX_VERSION).map_err(|e| e.to_string())?;
        db.set_setting("index.root", &root_str).map_err(|e| e.to_string())?;
        db.set_setting("index.created_at", &tunante_core::db::net::now_secs().to_string())
            .map_err(|e| e.to_string())?;
        let tracks = db.count_tracks().map(|(n, _)| n).unwrap_or(0);

        let _ = std::fs::remove_file(&tmp_path);
        db.vacuum_into(&tmp_path).map_err(|e| e.to_string())?;
        drop(db);
        if let Err(e) = std::fs::rename(&tmp_path, &index_path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(format!("{}: {e}", index_path.display()));
        }
        Ok(IndexSummary { files: files.len(), tracks, added, removed, index_path: index_path.clone() })
    })();
    remove_db_files(&work);
    let _ = std::fs::remove_file(&tmp_path);
    result
}

/// Where the working copy is kept: never inside the indexed folder, where
/// a sync client would pick up its journal files.
fn work_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir)
        .join("tunante")
}

fn remove_db_files(db: &Path) {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut p = db.as_os_str().to_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(p));
    }
}

/// Every file under `root` but dot-files and dot-folders: ('/'-separated
/// path relative to `root`, size, mtime).
fn listing(root: &Path) -> Vec<(String, i64, i64)> {
    let walk = WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || !e.file_name().to_string_lossy().starts_with('.'));
    let mut out = Vec::new();
    for e in walk {
        let e = match e {
            Ok(e) => e,
            Err(err) => {
                log::warn!("index: {err}");
                continue;
            }
        };
        if !e.file_type().is_file() {
            continue;
        }
        let Ok(rel) = e.path().strip_prefix(root) else { continue };
        let rel: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
        let Ok(meta) = e.metadata() else { continue };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        out.push((rel.join("/"), meta.len() as i64, mtime));
    }
    out
}
