//! Where the network-folder mirror lives, so local code can stay out of it.
//!
//! Every remote track's path is a path under this directory. Local scans, the
//! watcher, `prune_missing` and the folder views exclude it by prefix: a root
//! that happens to contain it (`~`, say) must never walk, watch or list the
//! mirror as if it were ordinary files.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static NET_ROOT: OnceLock<PathBuf> = OnceLock::new();

/// Set once at startup, before any scan. Later calls are ignored.
pub fn set_net_root(path: impl Into<PathBuf>) -> bool {
    NET_ROOT.set(path.into()).is_ok()
}

pub fn net_root() -> Option<&'static Path> {
    NET_ROOT.get().map(|p| p.as_path())
}

/// The root as a string with a trailing separator, for prefix tests on stored
/// path strings.
pub fn net_root_prefix() -> Option<String> {
    net_root().map(|p| {
        let s = p.to_string_lossy().to_string();
        if s.ends_with('/') || s.ends_with('\\') { s } else { format!("{s}{}", std::path::MAIN_SEPARATOR) }
    })
}

/// Whether `path` lies inside the mirror (or is the mirror itself).
pub fn is_in_mirror(path: &Path) -> bool {
    net_root().map(|r| path.starts_with(r)).unwrap_or(false)
}

pub fn is_in_mirror_str(path: &str) -> bool {
    is_in_mirror(Path::new(path))
}
