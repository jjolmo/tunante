use std::io::Write;
use std::ops::{ControlFlow, Range};

use crate::NetError;

/// One entry of a remote directory listing. `path` is '/'-separated and
/// relative to the source's root folder, with no leading slash ("" is the
/// root itself).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEntry {
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    /// Unix seconds.
    pub mtime: Option<i64>,
    /// WebDAV only.
    pub etag: Option<String>,
}

impl RemoteEntry {
    pub fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }

    pub fn validator(&self) -> Validator {
        Validator {
            size: self.size,
            mtime: self.mtime,
            etag: self.etag.clone(),
        }
    }
}

/// What a cached copy was downloaded under. A read refuses to mix versions:
/// etag when the server gives one, else size + mtime.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Validator {
    pub size: u64,
    pub mtime: Option<i64>,
    pub etag: Option<String>,
}

/// A remote file system. Blocking: every call runs on a worker thread.
///
/// A third backend (SMB, FTP, S3) implements these four methods; nothing
/// above this trait changes.
pub trait RemoteFs: Send + Sync {
    /// One directory level of `dir` (relative path, "" for the root).
    fn list(&self, dir: &str) -> Result<Vec<RemoteEntry>, NetError>;

    fn stat(&self, path: &str) -> Result<RemoteEntry, NetError>;

    /// Bytes `range` (or the whole file) of `path` into `out`. Refuses with
    /// `NetError::Changed` when the file no longer matches `expect`.
    /// `progress` sees the bytes written so far; `Break` cancels at the next
    /// chunk with `NetError::Cancelled`. Returns the bytes written.
    fn read(
        &self,
        path: &str,
        range: Option<Range<u64>>,
        expect: Option<&Validator>,
        out: &mut dyn Write,
        progress: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Result<u64, NetError>;

    /// Cheap reachability and auth check.
    fn ping(&self) -> Result<(), NetError>;

    /// Run a shell command on the server over the same connection: the exit
    /// status and the tail of its stdout and stderr. SFTP only.
    fn exec(&self, _command: &str, _timeout: std::time::Duration) -> Result<(i32, String), NetError> {
        Err(NetError::Io("this server cannot run commands".into()))
    }
}

/// Join a relative directory and a name.
pub fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

/// The parent of a relative path ("" for a top-level entry).
pub fn parent(path: &str) -> &str {
    path.rfind('/').map(|i| &path[..i]).unwrap_or("")
}
