use thiserror::Error;

/// Every way a remote operation fails, in the terms the UI shows.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum NetError {
    /// Unreachable: DNS, refused, timed out. Retried with backoff.
    #[error("server unreachable: {0}")]
    Offline(String),
    /// Wrong user or password, or a key the server refuses. Needs the user.
    #[error("authentication failed")]
    Auth,
    /// The SSH host key differs from the one accepted before. Never retried.
    #[error("host key changed: expected {expected}, got {got}")]
    HostKeyMismatch { expected: String, got: String },
    /// An SSH host seen for the first time: the user must accept the key.
    #[error("unknown host key {fingerprint}")]
    HostKeyUnknown { fingerprint: String },
    /// Certificate verification failed. `fingerprint` is the leaf's SHA-256,
    /// shown so the user can pin it.
    #[error("certificate not trusted: {reason}")]
    Tls {
        reason: String,
        fingerprint: Option<String>,
    },
    #[error("not found")]
    NotFound,
    /// The file changed on the server during the transfer.
    #[error("file changed on the server")]
    Changed,
    #[error("{0}")]
    Io(String),
    #[error("cancelled")]
    Cancelled,
}

impl NetError {
    /// Whether the reconnect loop may retry this on its own.
    pub fn is_transient(&self) -> bool {
        matches!(self, NetError::Offline(_) | NetError::Io(_))
    }
}

impl From<std::io::Error> for NetError {
    fn from(e: std::io::Error) -> Self {
        use std::io::ErrorKind::*;
        match e.kind() {
            NotFound => NetError::NotFound,
            ConnectionRefused | ConnectionReset | ConnectionAborted | TimedOut
            | HostUnreachable | NetworkUnreachable | NotConnected | AddrNotAvailable => {
                NetError::Offline(e.to_string())
            }
            _ => NetError::Io(e.to_string()),
        }
    }
}
