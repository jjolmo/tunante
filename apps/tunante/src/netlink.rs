//! The network cache as the player sees it, with or without the `net`
//! feature. Without it every track is local and nothing here does anything.

#[cfg(feature = "net")]
pub use tunante_net::cache::{FileStatus, Lease, NetCache, Prepared, TicketStatus};

#[cfg(not(feature = "net"))]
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
