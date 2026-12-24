//! The portable server index (`.tunante-index`): an ordinary library
//! database plus `index_files`, the folder's whole listing. Written by
//! `tunante --index`, read by the network indexer. See
//! `docs/network-folder-plan.md` §3.

use std::collections::HashMap;
use std::path::Path;

use rusqlite::{params, OptionalExtension};

use super::models::Track;
use super::{like_prefix, Database, DbError};

impl Database {
    /// The listing table, only ever present in an index file.
    pub fn ensure_index_files(&self) -> Result<(), DbError> {
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS index_files (
               path TEXT PRIMARY KEY,
               size INTEGER NOT NULL,
               mtime INTEGER NOT NULL
             );",
        )?;
        Ok(())
    }

    /// Replace the listing: '/'-separated paths relative to `index.root`.
    pub fn replace_index_files(&self, files: &[(String, i64, i64)]) -> Result<(), DbError> {
        self.conn.execute("DELETE FROM index_files", [])?;
        let mut st = self
            .conn
            .prepare_cached("INSERT OR REPLACE INTO index_files (path, size, mtime) VALUES (?1, ?2, ?3)")?;
        for (p, size, mtime) in files {
            st.execute(params![p, size, mtime])?;
        }
        Ok(())
    }

    /// Whether this database carries an index listing.
    pub fn has_index_files(&self) -> bool {
        self.conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'index_files'",
                [],
                |_| Ok(()),
            )
            .optional()
            .ok()
            .flatten()
            .is_some()
    }

    /// (relative path, size) of every listed file under `dir` ("" is all).
    pub fn index_files_under(&self, dir: &str) -> Result<Vec<(String, i64)>, DbError> {
        let dir = dir.trim_matches('/');
        let mut st = self
            .conn
            .prepare("SELECT path, size FROM index_files WHERE ?1 = '' OR path LIKE ?2 ESCAPE '\\'")?;
        let rows = st
            .query_map(params![dir, format!("{}/%", like_prefix(dir))], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Every track row under `folder` (`folder/…`, subsongs included),
    /// whatever the short-track setting says, with `modified_at`.
    pub fn tracks_under_unfiltered(&self, folder: &str) -> Result<Vec<Track>, DbError> {
        let prefix = format!("{}/", folder.trim_end_matches('/'));
        let mut st = self.conn.prepare(
            "SELECT id, path, title, artist, album, album_artist, track_number, disc_number, duration_ms,
                    sample_rate, channels, bitrate, codec, file_size, has_artwork, rating, header_game, modified_at
             FROM tracks WHERE path LIKE ?1 ESCAPE '\\'",
        )?;
        let rows = st
            .query_map(params![format!("{}%", like_prefix(&prefix))], |row| {
                Ok(Track {
                    id: row.get(0)?,
                    path: row.get(1)?,
                    title: row.get(2)?,
                    artist: row.get(3)?,
                    album: row.get(4)?,
                    album_artist: row.get(5)?,
                    track_number: row.get(6)?,
                    disc_number: row.get(7)?,
                    duration_ms: row.get(8)?,
                    sample_rate: row.get(9)?,
                    channels: row.get(10)?,
                    bitrate: row.get(11)?,
                    codec: row.get(12)?,
                    file_size: row.get(13)?,
                    has_artwork: row.get(14)?,
                    rating: row.get(15)?,
                    header_game: row.get(16)?,
                    modified_at: row.get(17)?,
                    ..Default::default()
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Scan stamps of the files under `folder`, by path.
    pub fn scan_stamps_under(&self, folder: &str) -> Result<HashMap<String, (i64, i64, i64)>, DbError> {
        let prefix = format!("{}/", folder.trim_end_matches('/'));
        let mut st = self.conn.prepare(
            "SELECT path, file_size, modified_at, flavor FROM scan_stamps WHERE path LIKE ?1 ESCAPE '\\'",
        )?;
        let rows = st
            .query_map(params![format!("{}%", like_prefix(&prefix))], |r| {
                Ok((r.get::<_, String>(0)?, (r.get(1)?, r.get(2)?, r.get(3)?)))
            })?
            .collect::<Result<HashMap<_, _>, _>>()?;
        Ok(rows)
    }

    /// Write a compact, self-contained copy of this database to `dest`
    /// (which must not exist): no `-wal`, no `-shm` beside it.
    pub fn vacuum_into(&self, dest: &Path) -> Result<(), DbError> {
        self.conn
            .execute("VACUUM INTO ?1", params![dest.to_string_lossy().as_ref()])?;
        Ok(())
    }

    /// The id of the track at exactly `path`.
    pub fn track_id_by_path(&self, path: &str) -> Result<Option<String>, DbError> {
        Ok(self
            .conn
            .query_row("SELECT id FROM tracks WHERE path = ?1", [path], |r| r.get(0))
            .optional()?)
    }

    /// Point playlist entries of one track at another, before the first goes
    /// (a names-only stub replaced by its file's first subsong).
    pub fn move_playlist_rows(&self, from_id: &str, to_id: &str) -> Result<usize, DbError> {
        if from_id == to_id {
            return Ok(0);
        }
        Ok(self.conn.execute(
            "UPDATE playlist_tracks SET track_id = ?2 WHERE track_id = ?1",
            params![from_id, to_id],
        )?)
    }
}
