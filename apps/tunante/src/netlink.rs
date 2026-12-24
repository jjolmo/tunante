//! The network cache as the player sees it, with or without the `net`
//! feature. Without it every track is local and nothing here does anything.

#[cfg(feature = "net")]
pub use tunante_net::cache::{FileStatus, Lease, NetCache, Prepared, TicketStatus};

/// Download a remote track's whole file set now, on the calling (worker)
/// thread, and hold it until the returned lease drops. `None` for local paths.
#[cfg(feature = "net")]
pub fn materialise(
    net: Option<&NetCache>,
    path: &str,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<Option<Lease>, String> {
    let Some(net) = net.filter(|n| n.is_mirror_path(path)) else { return Ok(None) };
    let paths = net
        .fetch_set_blocking(path, tunante_net::cache::Priority::Now, cancel)
        .map_err(|e| tunante_helper::netops::error_words(&e))?;
    Ok(Some(net.lease(paths)))
}

#[cfg(not(feature = "net"))]
pub fn materialise(
    _: Option<&NetCache>,
    _: &str,
    _: &std::sync::atomic::AtomicBool,
) -> Result<Option<Lease>, String> {
    Ok(None)
}

// Mirrors the real API; without the feature only `Local` is ever reached.
#[cfg(not(feature = "net"))]
#[allow(dead_code)]
mod stub {
    #[derive(Clone)]
    pub struct Lease;
    #[derive(Clone)]
    pub struct NetCache;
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
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum FileStatus {
        Local,
        Remote,
        Queued,
        Downloading(u8),
        Cached,
        Pinned,
        Unavailable,
    }
    impl NetCache {
        pub fn prepare(&self, _: &str) -> Prepared {
            Prepared::Local
        }
        pub fn poll_ticket(&self, _: u64) -> TicketStatus {
            TicketStatus::Failed(String::new())
        }
        pub fn drop_ticket(&self, _: u64) {}
        pub fn set_window(&self, _: &[String]) {}
        pub fn ticket_progress(&self) -> (u64, u64) {
            (0, 0)
        }
        pub fn file_status(&self, _: &str) -> FileStatus {
            FileStatus::Local
        }
        pub fn is_mirror_path(&self, _: &str) -> bool {
            false
        }
    }
}

#[cfg(not(feature = "net"))]
pub use stub::*;
