//! Network folders: a WebDAV or SFTP folder browsed and played like a local
//! one, through a local mirror of the remote tree.
//!
//! Nothing here decodes: the decoder only ever sees complete files in the
//! mirror, next to the companions their format needs. See
//! `docs/network-folder-plan.md` for why.

pub mod backend;
pub mod cache;
pub mod companions;
pub mod error;
pub mod mirror;
pub mod secrets;
pub mod sftp;
pub mod source;
pub mod webdav;

pub use backend::{RemoteEntry, RemoteFs, Validator};
pub use error::NetError;
pub use source::{connect, Auth, Kind, SourceConfig};
