use serde::{Deserialize, Serialize};

use crate::{NetError, RemoteFs};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Webdav,
    Sftp,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Webdav => "webdav",
            Kind::Sftp => "sftp",
        }
    }
    pub fn parse(s: &str) -> Option<Kind> {
        match s {
            "webdav" => Some(Kind::Webdav),
            "sftp" => Some(Kind::Sftp),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Auth {
    None,
    Password,
    Key,
    Agent,
}

impl Auth {
    pub fn as_str(self) -> &'static str {
        match self {
            Auth::None => "none",
            Auth::Password => "password",
            Auth::Key => "key",
            Auth::Agent => "agent",
        }
    }
    pub fn parse(s: &str) -> Auth {
        match s {
            "password" => Auth::Password,
            "key" => Auth::Key,
            "agent" => Auth::Agent,
            _ => Auth::None,
        }
    }
}

/// How to reach one source. Mirrors a `net_sources` row, minus the secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceConfig {
    pub kind: Kind,
    /// WebDAV: the collection URL (`https://host/dav/música`).
    /// SFTP: `sftp://user@host:port/path`.
    pub url: String,
    pub username: String,
    pub auth: Auth,
    /// SFTP private key file.
    pub key_path: Option<String>,
    /// SFTP: accepted host key, `ssh-ed25519 SHA256:…`.
    pub host_key: Option<String>,
    /// WebDAV: accepted leaf certificate SHA-256 (hex, colon-separated).
    pub tls_pin: Option<String>,
    pub allow_plain_http: bool,
}

/// Parsed `sftp://[user@]host[:port][/path]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SftpUrl {
    pub host: String,
    pub port: u16,
    pub user: Option<String>,
    pub path: String,
}

pub fn parse_sftp_url(url: &str) -> Option<SftpUrl> {
    let rest = url.strip_prefix("sftp://")?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (user, hostport) = match authority.rfind('@') {
        Some(i) => (Some(authority[..i].to_string()), &authority[i + 1..]),
        None => (None, authority),
    };
    let (host, port) = if let Some(h) = hostport.strip_prefix('[') {
        let end = h.find(']')?;
        let port = h[end + 1..]
            .strip_prefix(':')
            .and_then(|p| p.parse().ok())
            .unwrap_or(22);
        (h[..end].to_string(), port)
    } else {
        match hostport.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse().ok()?),
            None => (hostport.to_string(), 22),
        }
    };
    if host.is_empty() {
        return None;
    }
    let path = percent_encoding::percent_decode_str(path)
        .decode_utf8_lossy()
        .into_owned();
    Some(SftpUrl {
        host,
        port,
        user,
        path,
    })
}

/// Open a backend for `cfg`. `secret` is the password or key passphrase.
pub fn connect(cfg: &SourceConfig, secret: Option<&str>) -> Result<Box<dyn RemoteFs>, NetError> {
    match cfg.kind {
        Kind::Webdav => Ok(Box::new(crate::webdav::WebDav::new(cfg, secret)?)),
        Kind::Sftp => Ok(Box::new(crate::sftp::Sftp::connect(cfg, secret)?)),
    }
}

/// Everything but RFC 3986 unreserved characters is escaped in a segment.
const SEGMENT: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// A remote folder spelled one way: "/" or "/a/b", no empty or "." segments.
pub fn normalize_folder(folder: &str) -> String {
    let segs: Vec<&str> = folder
        .trim()
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    format!("/{}", segs.join("/"))
}

fn encode_folder(folder: &str) -> String {
    let mut out = String::new();
    for seg in normalize_folder(folder).split('/').filter(|s| !s.is_empty()) {
        out.push('/');
        out.extend(percent_encoding::utf8_percent_encode(seg, SEGMENT));
    }
    out
}

/// The WebDAV collection URL of `folder` (decoded) under `server`. The root
/// gives back `server` as typed.
pub fn webdav_url(server: &str, folder: &str) -> String {
    let server = server.trim();
    let tail = encode_folder(folder);
    if tail.is_empty() {
        return server.to_string();
    }
    format!("{}{tail}", server.trim_end_matches('/'))
}

/// The decoded folder of `url` below `server`, when it lies under it.
pub fn webdav_folder(server: &str, url: &str) -> Option<String> {
    let base = server.trim().trim_end_matches('/');
    let rest = url.trim().strip_prefix(base)?;
    if !rest.is_empty() && !rest.starts_with('/') {
        return None;
    }
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    Some(normalize_folder(
        &percent_encoding::percent_decode_str(rest).decode_utf8_lossy(),
    ))
}

/// `sftp://host:port/folder`, the folder percent-encoded.
pub fn sftp_url(host: &str, port: u16, folder: &str) -> String {
    let host = host.trim();
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let tail = encode_folder(folder);
    format!("sftp://{host}:{port}{}", if tail.is_empty() { "/" } else { &tail })
}
