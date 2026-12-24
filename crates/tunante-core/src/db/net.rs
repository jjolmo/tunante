//! Tables for network folders: sources, the mirror's listing and cache state,
//! pins and rating tombstones. See `docs/network-folder-plan.md` §2.6.

use rusqlite::{params, OptionalExtension, Row};

use super::{like_prefix, Database, DbError};

pub(super) const NET_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS net_sources (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  kind TEXT NOT NULL,
  url TEXT NOT NULL,
  username TEXT NOT NULL DEFAULT '',
  auth TEXT NOT NULL DEFAULT 'none',
  key_path TEXT,
  secret_ref TEXT,
  host_key TEXT,
  tls_pin TEXT,
  allow_plain_http INTEGER NOT NULL DEFAULT 0,
  dir_etags_propagate INTEGER NOT NULL DEFAULT 0,
  mirror_root TEXT NOT NULL UNIQUE,
  last_ok_at INTEGER,
  last_error TEXT,
  server_url TEXT
);
CREATE TABLE IF NOT EXISTS net_dirs (
  source_id TEXT NOT NULL REFERENCES net_sources(id) ON DELETE CASCADE,
  remote_dir TEXT NOT NULL,
  mirror_dir TEXT NOT NULL,
  etag TEXT,
  total_size INTEGER NOT NULL DEFAULT 0,
  whole_dir INTEGER NOT NULL DEFAULT 0,
  empty_listings INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (source_id, remote_dir),
  UNIQUE (source_id, mirror_dir)
);
CREATE TABLE IF NOT EXISTS net_files (
  path TEXT PRIMARY KEY,
  source_id TEXT NOT NULL REFERENCES net_sources(id) ON DELETE CASCADE,
  remote_path TEXT,
  size INTEGER NOT NULL DEFAULT 0,
  mtime INTEGER,
  etag TEXT,
  cached INTEGER NOT NULL DEFAULT 0,
  cached_size INTEGER NOT NULL DEFAULT 0,
  cached_etag TEXT,
  cached_mtime INTEGER,
  role TEXT NOT NULL,
  pinned INTEGER NOT NULL DEFAULT 0,
  needs_full_probe INTEGER NOT NULL DEFAULT 0,
  probe_failed_stamp TEXT,
  last_used_at INTEGER
);
CREATE INDEX IF NOT EXISTS net_files_lru ON net_files(source_id, cached, pinned, last_used_at);
CREATE INDEX IF NOT EXISTS net_files_remote ON net_files(source_id, remote_path);
CREATE TABLE IF NOT EXISTS net_pins (
  source_id TEXT NOT NULL REFERENCES net_sources(id) ON DELETE CASCADE,
  kind TEXT NOT NULL,
  target TEXT NOT NULL,
  PRIMARY KEY (source_id, kind, target)
);
CREATE TABLE IF NOT EXISTS net_deps (
  path TEXT NOT NULL REFERENCES net_files(path) ON DELETE CASCADE,
  dep_path TEXT NOT NULL,
  PRIMARY KEY (path, dep_path)
);
CREATE TABLE IF NOT EXISTS net_rating_tombstones (
  source_id TEXT NOT NULL REFERENCES net_sources(id) ON DELETE CASCADE,
  file_name TEXT NOT NULL,
  subsong INTEGER,
  size INTEGER NOT NULL,
  etag TEXT,
  rating INTEGER NOT NULL
);
";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetSourceRow {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub url: String,
    pub username: String,
    pub auth: String,
    pub key_path: Option<String>,
    pub secret_ref: Option<String>,
    pub host_key: Option<String>,
    pub tls_pin: Option<String>,
    pub allow_plain_http: bool,
    pub dir_etags_propagate: bool,
    pub mirror_root: String,
    pub last_ok_at: Option<i64>,
    pub last_error: Option<String>,
    /// WebDAV: the server part of `url` as the user typed it, so the edit
    /// form can split it into server and folder again.
    pub server_url: Option<String>,
}

/// Columns added after the first release of these tables. Each fails
/// harmlessly once the column exists.
pub(super) fn migrate(conn: &rusqlite::Connection) {
    let _ = conn.execute_batch("ALTER TABLE net_sources ADD COLUMN server_url TEXT;");
    let _ = conn.execute_batch("ALTER TABLE net_sources ADD COLUMN index_validator TEXT;");
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetDirRow {
    pub source_id: String,
    pub remote_dir: String,
    pub mirror_dir: String,
    pub etag: Option<String>,
    pub total_size: i64,
    pub whole_dir: bool,
    pub empty_listings: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetFileRow {
    pub path: String,
    pub source_id: String,
    pub remote_path: Option<String>,
    pub size: i64,
    pub mtime: Option<i64>,
    pub etag: Option<String>,
    pub cached: bool,
    pub cached_size: i64,
    pub cached_etag: Option<String>,
    pub cached_mtime: Option<i64>,
    pub role: String,
    pub pinned: bool,
    pub needs_full_probe: bool,
    pub probe_failed_stamp: Option<String>,
    pub last_used_at: Option<i64>,
}

const SOURCE_COLS: &str = "id, name, kind, url, username, auth, key_path, secret_ref, host_key, \
    tls_pin, allow_plain_http, dir_etags_propagate, mirror_root, last_ok_at, last_error, server_url";
const FILE_COLS: &str = "path, source_id, remote_path, size, mtime, etag, cached, cached_size, \
    cached_etag, cached_mtime, role, pinned, needs_full_probe, probe_failed_stamp, last_used_at";
const DIR_COLS: &str = "source_id, remote_dir, mirror_dir, etag, total_size, whole_dir, empty_listings";

fn source_row(r: &Row) -> rusqlite::Result<NetSourceRow> {
    Ok(NetSourceRow {
        id: r.get(0)?,
        name: r.get(1)?,
        kind: r.get(2)?,
        url: r.get(3)?,
        username: r.get(4)?,
        auth: r.get(5)?,
        key_path: r.get(6)?,
        secret_ref: r.get(7)?,
        host_key: r.get(8)?,
        tls_pin: r.get(9)?,
        allow_plain_http: r.get(10)?,
        dir_etags_propagate: r.get(11)?,
        mirror_root: r.get(12)?,
        last_ok_at: r.get(13)?,
        last_error: r.get(14)?,
        server_url: r.get(15)?,
    })
}

fn file_row(r: &Row) -> rusqlite::Result<NetFileRow> {
    Ok(NetFileRow {
        path: r.get(0)?,
        source_id: r.get(1)?,
        remote_path: r.get(2)?,
        size: r.get(3)?,
        mtime: r.get(4)?,
        etag: r.get(5)?,
        cached: r.get(6)?,
        cached_size: r.get(7)?,
        cached_etag: r.get(8)?,
        cached_mtime: r.get(9)?,
        role: r.get(10)?,
        pinned: r.get(11)?,
        needs_full_probe: r.get(12)?,
        probe_failed_stamp: r.get(13)?,
        last_used_at: r.get(14)?,
    })
}

fn dir_row(r: &Row) -> rusqlite::Result<NetDirRow> {
    Ok(NetDirRow {
        source_id: r.get(0)?,
        remote_dir: r.get(1)?,
        mirror_dir: r.get(2)?,
        etag: r.get(3)?,
        total_size: r.get(4)?,
        whole_dir: r.get(5)?,
        empty_listings: r.get(6)?,
    })
}

pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl Database {
    // ---- sources ----

    pub fn net_sources(&self) -> Result<Vec<NetSourceRow>, DbError> {
        let mut st = self.conn.prepare(&format!("SELECT {SOURCE_COLS} FROM net_sources ORDER BY name"))?;
        let rows = st.query_map([], source_row)?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn net_source(&self, id: &str) -> Result<Option<NetSourceRow>, DbError> {
        Ok(self
            .conn
            .query_row(&format!("SELECT {SOURCE_COLS} FROM net_sources WHERE id = ?1"), [id], source_row)
            .optional()?)
    }

    pub fn upsert_net_source(&self, s: &NetSourceRow) -> Result<(), DbError> {
        self.conn.execute(
            &format!(
                "INSERT INTO net_sources ({SOURCE_COLS}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)
                 ON CONFLICT(id) DO UPDATE SET name=excluded.name, kind=excluded.kind, url=excluded.url,
                   username=excluded.username, auth=excluded.auth, key_path=excluded.key_path,
                   secret_ref=excluded.secret_ref, host_key=excluded.host_key, tls_pin=excluded.tls_pin,
                   allow_plain_http=excluded.allow_plain_http, dir_etags_propagate=excluded.dir_etags_propagate,
                   last_ok_at=excluded.last_ok_at, last_error=excluded.last_error,
                   server_url=excluded.server_url"
            ),
            params![
                s.id, s.name, s.kind, s.url, s.username, s.auth, s.key_path, s.secret_ref, s.host_key,
                s.tls_pin, s.allow_plain_http, s.dir_etags_propagate, s.mirror_root, s.last_ok_at,
                s.last_error, s.server_url
            ],
        )?;
        Ok(())
    }

    pub fn set_net_source_status(&self, id: &str, ok: bool, error: Option<&str>) -> Result<(), DbError> {
        if ok {
            self.conn.execute(
                "UPDATE net_sources SET last_ok_at = ?2, last_error = NULL WHERE id = ?1",
                params![id, now_secs()],
            )?;
        } else {
            self.conn.execute("UPDATE net_sources SET last_error = ?2 WHERE id = ?1", params![id, error])?;
        }
        Ok(())
    }

    pub fn set_net_source_dir_etags(&self, id: &str, propagate: bool) -> Result<(), DbError> {
        self.conn.execute(
            "UPDATE net_sources SET dir_etags_propagate = ?2 WHERE id = ?1",
            params![id, propagate],
        )?;
        Ok(())
    }

    /// What the last import of a server index read: where it was and its
    /// size, mtime and etag, so an unchanged index costs one request.
    pub fn net_source_index_validator(&self, id: &str) -> Result<Option<String>, DbError> {
        Ok(self
            .conn
            .query_row("SELECT index_validator FROM net_sources WHERE id = ?1", [id], |r| r.get(0))
            .optional()?
            .flatten())
    }

    pub fn set_net_source_index_validator(&self, id: &str, v: Option<&str>) -> Result<(), DbError> {
        self.conn.execute("UPDATE net_sources SET index_validator = ?2 WHERE id = ?1", params![id, v])?;
        Ok(())
    }

    /// Delete a source and everything under its mirror root: tracks (with
    /// their FTS and playlist rows), stamps, the monitored root, and the net
    /// tables by cascade. No keep list: other roots never cover the mirror.
    pub fn delete_net_source(&self, id: &str) -> Result<(), DbError> {
        let Some(src) = self.net_source(id)? else { return Ok(()) };
        self.remove_tracks_by_folder_path(&src.mirror_root)?;
        self.conn.execute("DELETE FROM monitored_folders WHERE path = ?1", [&src.mirror_root])?;
        self.conn.execute("DELETE FROM pinned_folders WHERE path = ?1 OR path LIKE ?2 ESCAPE '\\'",
            params![src.mirror_root, format!("{}/%", like_prefix(&src.mirror_root))])?;
        self.conn.execute("DELETE FROM net_sources WHERE id = ?1", [id])?;
        self.invalidate_classifier_everywhere()?;
        Ok(())
    }

    // ---- directories ----

    pub fn net_dirs(&self, source_id: &str) -> Result<Vec<NetDirRow>, DbError> {
        let mut st = self.conn.prepare(&format!("SELECT {DIR_COLS} FROM net_dirs WHERE source_id = ?1"))?;
        let rows = st.query_map([source_id], dir_row)?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Every renamed directory of every source: (absolute mirror dir, remote
    /// name of its last component). For the classifier and the tree.
    pub fn net_renamed_dirs(&self) -> Result<Vec<(String, String)>, DbError> {
        let mut st = self.conn.prepare(
            "SELECT s.mirror_root, d.mirror_dir, d.remote_dir FROM net_dirs d
             JOIN net_sources s ON s.id = d.source_id WHERE d.mirror_dir != d.remote_dir",
        )?;
        let rows = st
            .query_map([], |r| {
                let root: String = r.get(0)?;
                let mdir: String = r.get(1)?;
                let rdir: String = r.get(2)?;
                let name = rdir.rsplit('/').next().unwrap_or(&rdir).to_string();
                Ok((format!("{root}/{mdir}"), name))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn upsert_net_dir(&self, d: &NetDirRow) -> Result<(), DbError> {
        self.conn.execute(
            &format!(
                "INSERT INTO net_dirs ({DIR_COLS}) VALUES (?1,?2,?3,?4,?5,?6,?7)
                 ON CONFLICT(source_id, remote_dir) DO UPDATE SET etag=excluded.etag,
                   total_size=excluded.total_size, empty_listings=excluded.empty_listings,
                   whole_dir=MAX(net_dirs.whole_dir, excluded.whole_dir)"
            ),
            params![d.source_id, d.remote_dir, d.mirror_dir, d.etag, d.total_size, d.whole_dir, d.empty_listings],
        )?;
        Ok(())
    }

    pub fn set_net_dir_whole(&self, source_id: &str, remote_dir: &str) -> Result<(), DbError> {
        self.conn.execute(
            "UPDATE net_dirs SET whole_dir = 1 WHERE source_id = ?1 AND remote_dir = ?2",
            params![source_id, remote_dir],
        )?;
        Ok(())
    }

    /// Forget a directory and everything below it (rows only).
    pub fn delete_net_dir_subtree(&self, source_id: &str, remote_dir: &str) -> Result<(), DbError> {
        let pat = format!("{}/%", like_prefix(remote_dir));
        self.conn.execute(
            "DELETE FROM net_dirs WHERE source_id = ?1 AND (remote_dir = ?2 OR remote_dir LIKE ?3 ESCAPE '\\')",
            params![source_id, remote_dir, pat],
        )?;
        self.conn.execute(
            "DELETE FROM net_files WHERE source_id = ?1 AND (remote_path LIKE ?3 ESCAPE '\\' OR
               (?2 = '' AND remote_path IS NOT NULL))",
            params![source_id, remote_dir, pat],
        )?;
        Ok(())
    }

    // ---- files ----

    pub fn net_files(&self, source_id: &str) -> Result<Vec<NetFileRow>, DbError> {
        let mut st = self.conn.prepare(&format!("SELECT {FILE_COLS} FROM net_files WHERE source_id = ?1"))?;
        let rows = st.query_map([source_id], file_row)?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn all_net_files(&self) -> Result<Vec<NetFileRow>, DbError> {
        let mut st = self.conn.prepare(&format!("SELECT {FILE_COLS} FROM net_files"))?;
        let rows = st.query_map([], file_row)?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn net_file(&self, path: &str) -> Result<Option<NetFileRow>, DbError> {
        Ok(self
            .conn
            .query_row(&format!("SELECT {FILE_COLS} FROM net_files WHERE path = ?1"), [path], file_row)
            .optional()?)
    }

    /// Record a file as listed. Keeps the cache columns of an existing row;
    /// a changed validator is the caller's business (see `invalidate`).
    pub fn upsert_net_file_listing(&self, f: &NetFileRow) -> Result<(), DbError> {
        self.conn.execute(
            &format!(
                "INSERT INTO net_files ({FILE_COLS}) VALUES (?1,?2,?3,?4,?5,?6,0,0,NULL,NULL,?7,0,0,NULL,NULL)
                 ON CONFLICT(path) DO UPDATE SET remote_path=excluded.remote_path, size=excluded.size,
                   mtime=excluded.mtime, etag=excluded.etag,
                   role=CASE WHEN net_files.role IN ('track','companion') AND excluded.role IN ('other','art')
                             THEN net_files.role ELSE excluded.role END"
            ),
            params![f.path, f.source_id, f.remote_path, f.size, f.mtime, f.etag, f.role],
        )?;
        Ok(())
    }

    pub fn set_net_file_role(&self, path: &str, role: &str) -> Result<(), DbError> {
        self.conn.execute(
            "UPDATE net_files SET role = ?2 WHERE path = ?1 AND role NOT IN ('track', 'local_art')",
            params![path, role],
        )?;
        Ok(())
    }

    pub fn set_net_file_cached(
        &self,
        path: &str,
        cached: bool,
        size: i64,
        etag: Option<&str>,
        mtime: Option<i64>,
    ) -> Result<(), DbError> {
        self.conn.execute(
            "UPDATE net_files SET cached = ?2, cached_size = ?3, cached_etag = ?4, cached_mtime = ?5 WHERE path = ?1",
            params![path, cached, if cached { size } else { 0 }, etag, mtime],
        )?;
        Ok(())
    }

    pub fn insert_local_art(&self, path: &str, source_id: &str, size: i64) -> Result<(), DbError> {
        self.conn.execute(
            "INSERT INTO net_files (path, source_id, remote_path, size, cached, cached_size, role)
             VALUES (?1, ?2, NULL, ?3, 1, ?3, 'local_art')
             ON CONFLICT(path) DO UPDATE SET cached = 1, cached_size = ?3",
            params![path, source_id, size],
        )?;
        Ok(())
    }

    pub fn delete_net_file(&self, path: &str) -> Result<(), DbError> {
        self.conn.execute("DELETE FROM net_files WHERE path = ?1", [path])?;
        Ok(())
    }

    pub fn touch_net_files(&self, paths: &[String]) -> Result<(), DbError> {
        let now = now_secs();
        for p in paths {
            self.conn.execute("UPDATE net_files SET last_used_at = ?2 WHERE path = ?1", params![p, now])?;
        }
        Ok(())
    }

    pub fn set_net_file_probe(&self, path: &str, needs_full: bool, failed_stamp: Option<&str>) -> Result<(), DbError> {
        self.conn.execute(
            "UPDATE net_files SET needs_full_probe = ?2, probe_failed_stamp = ?3 WHERE path = ?1",
            params![path, needs_full, failed_stamp],
        )?;
        Ok(())
    }

    pub fn set_net_files_pinned(&self, source_id: &str, pinned: &[String]) -> Result<(), DbError> {
        self.conn.execute("UPDATE net_files SET pinned = 0 WHERE source_id = ?1", [source_id])?;
        for p in pinned {
            self.conn.execute("UPDATE net_files SET pinned = 1 WHERE path = ?1", [p])?;
        }
        Ok(())
    }

    /// Bytes held by cached files: (all cached, of which pinned).
    pub fn net_cache_usage(&self) -> Result<(i64, i64), DbError> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(SUM(cached_size), 0), COALESCE(SUM(CASE WHEN pinned = 1 THEN cached_size END), 0)
             FROM net_files WHERE cached = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }

    /// Cached, unpinned files in eviction order: never-played non-art first,
    /// then played by age, then art; ties put tracks before companions.
    pub fn net_eviction_candidates(&self) -> Result<Vec<NetFileRow>, DbError> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {FILE_COLS} FROM net_files WHERE cached = 1 AND pinned = 0 AND role != 'local_art'
             ORDER BY CASE WHEN role = 'art' THEN 2 WHEN last_used_at IS NULL THEN 0 ELSE 1 END,
                      last_used_at, CASE role WHEN 'track' THEN 0 ELSE 1 END"
        ))?;
        let rows = st.query_map([], file_row)?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // ---- pins ----

    pub fn net_pins(&self, source_id: &str) -> Result<Vec<(String, String)>, DbError> {
        let mut st = self.conn.prepare("SELECT kind, target FROM net_pins WHERE source_id = ?1")?;
        let rows = st
            .query_map([source_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn add_net_pin(&self, source_id: &str, kind: &str, target: &str) -> Result<(), DbError> {
        self.conn.execute(
            "INSERT OR IGNORE INTO net_pins (source_id, kind, target) VALUES (?1, ?2, ?3)",
            params![source_id, kind, target],
        )?;
        Ok(())
    }

    pub fn remove_net_pin(&self, source_id: &str, kind: &str, target: &str) -> Result<(), DbError> {
        self.conn.execute(
            "DELETE FROM net_pins WHERE source_id = ?1 AND kind = ?2 AND target = ?3",
            params![source_id, kind, target],
        )?;
        Ok(())
    }

    // ---- PSF lib dependencies ----

    pub fn set_net_deps(&self, path: &str, deps: &[String]) -> Result<(), DbError> {
        self.conn.execute("DELETE FROM net_deps WHERE path = ?1", [path])?;
        for d in deps {
            self.conn.execute(
                "INSERT OR IGNORE INTO net_deps (path, dep_path) VALUES (?1, ?2)",
                params![path, d],
            )?;
        }
        Ok(())
    }

    pub fn net_deps(&self, path: &str) -> Result<Vec<String>, DbError> {
        let mut st = self.conn.prepare("SELECT dep_path FROM net_deps WHERE path = ?1")?;
        let rows = st.query_map([path], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // ---- rating tombstones ----

    pub fn add_rating_tombstone(
        &self,
        source_id: &str,
        file_name: &str,
        subsong: Option<i64>,
        size: i64,
        etag: Option<&str>,
        rating: i32,
    ) -> Result<(), DbError> {
        self.conn.execute(
            "INSERT INTO net_rating_tombstones (source_id, file_name, subsong, size, etag, rating)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![source_id, file_name, subsong, size, etag, rating],
        )?;
        Ok(())
    }

    /// Ratings kept for a file that matches by name and size (or etag),
    /// consumed: (subsong, rating).
    pub fn take_rating_tombstones(
        &self,
        source_id: &str,
        file_name: &str,
        size: i64,
        etag: Option<&str>,
    ) -> Result<Vec<(Option<i64>, i32)>, DbError> {
        let mut st = self.conn.prepare(
            "SELECT subsong, rating FROM net_rating_tombstones WHERE source_id = ?1 AND file_name = ?2
               AND (size = ?3 OR (etag IS NOT NULL AND etag = ?4))",
        )?;
        let rows = st
            .query_map(params![source_id, file_name, size, etag], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        if !rows.is_empty() {
            self.conn.execute(
                "DELETE FROM net_rating_tombstones WHERE source_id = ?1 AND file_name = ?2
                   AND (size = ?3 OR (etag IS NOT NULL AND etag = ?4))",
                params![source_id, file_name, size, etag],
            )?;
        }
        Ok(rows)
    }

    /// (path, rating) of every rated track row under `prefix` (a mirror file
    /// path, matching `file` and `file#n`).
    pub fn rated_rows_for_file(&self, file_path: &str) -> Result<Vec<(String, i32)>, DbError> {
        let mut st = self.conn.prepare(
            "SELECT path, rating FROM tracks WHERE rating > 0 AND (path = ?1 OR path LIKE ?2 ESCAPE '\\')",
        )?;
        let rows = st
            .query_map(params![file_path, format!("{}#%", like_prefix(file_path))], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn set_rating_by_path(&self, path: &str, rating: i32) -> Result<(), DbError> {
        self.conn.execute("UPDATE tracks SET rating = ?2 WHERE path = ?1", params![path, rating])?;
        Ok(())
    }

    /// Track paths (`file` and `file#n`) for a mirror file.
    pub fn track_paths_for_file(&self, file_path: &str) -> Result<Vec<String>, DbError> {
        let mut st = self.conn.prepare("SELECT path FROM tracks WHERE path = ?1 OR path LIKE ?2 ESCAPE '\\'")?;
        let rows = st
            .query_map(params![file_path, format!("{}#%", like_prefix(file_path))], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}
