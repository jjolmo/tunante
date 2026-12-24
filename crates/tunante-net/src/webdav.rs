//! WebDAV over ureq 3, with a TLS connector that can pin a certificate the
//! normal roots do not trust (self-signed NAS certificates).

use std::fmt;
use std::io::{Read, Write};
use std::ops::{ControlFlow, Range};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use base64::Engine;
use parking_lot::Mutex;
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use quick_xml::events::Event;
use quick_xml::Reader;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, RootCertStore, StreamOwned};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;
use ureq::config::RedirectAuthHeaders;
use ureq::http::{self, Method, Response, StatusCode};
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::time::Duration as UreqDuration;
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, Either, LazyBuffers, NextTimeout, TcpConnector,
    Transport, TransportAdapter,
};
use ureq::{Agent, Body};

use crate::backend::{join, RemoteEntry, RemoteFs, Validator};
use crate::{Auth, NetError, SourceConfig};

/// No byte for this long on an open connection counts as a dead server.
// Seafile's seafdav takes well over 30 s to start answering a PROPFIND on a
// folder with thousands of files; a shorter wait read as the server being down.
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const CHUNK: usize = 64 * 1024;
/// Upper bound for one PROPFIND answer (a Depth 1 listing of a huge folder).
const MAX_PROPFIND_BODY: u64 = 64 * 1024 * 1024;

const PROPFIND_BODY: &str = concat!(
    r#"<?xml version="1.0" encoding="utf-8"?>"#,
    r#"<d:propfind xmlns:d="DAV:"><d:prop>"#,
    r#"<d:resourcetype/><d:getcontentlength/><d:getlastmodified/><d:getetag/>"#,
    r#"</d:prop></d:propfind>"#
);

/// Everything but RFC 3986 unreserved characters is escaped in a segment.
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

pub struct WebDav {
    agent: Agent,
    /// `scheme://host[:port]`, no trailing slash.
    origin: String,
    /// Decoded path segments of the source's collection URL.
    base: Vec<String>,
    authorization: Option<String>,
    /// Leaf fingerprint of the last certificate the verifier refused.
    seen_cert: Arc<Mutex<Option<String>>>,
    owncloud: AtomicBool,
}

impl WebDav {
    pub fn new(cfg: &SourceConfig, secret: Option<&str>) -> Result<Self, NetError> {
        let (scheme, origin, path) = split_url(&cfg.url)?;
        if scheme == "http" && !cfg.allow_plain_http {
            return Err(NetError::Io(
                "plain http:// sends the password unencrypted; use https:// or allow plain HTTP"
                    .into(),
            ));
        }
        let base = segments(&path);

        let authorization = match cfg.auth {
            Auth::Password => {
                let creds = format!("{}:{}", cfg.username, secret.unwrap_or(""));
                Some(format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD.encode(creds)
                ))
            }
            _ => None,
        };

        let seen_cert = Arc::new(Mutex::new(None));
        let tls = PinnedTls::new(cfg.tls_pin.clone(), seen_cert.clone())?;

        let config = Agent::config_builder()
            .allow_non_standard_methods(true)
            .http_status_as_error(false)
            .redirect_auth_headers(RedirectAuthHeaders::SameHost)
            .timeout_resolve(Some(Duration::from_secs(10)))
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(None)
            .timeout_recv_body(None)
            .user_agent(concat!("tunante/", env!("CARGO_PKG_VERSION")))
            .build();
        let connector = ().chain(TcpConnector::default()).chain(tls);
        let agent = Agent::with_parts(config, connector, DefaultResolver::default());

        Ok(WebDav {
            agent,
            origin,
            base,
            authorization,
            seen_cert,
            owncloud: AtomicBool::new(false),
        })
    }

    /// Whether the server is Nextcloud/ownCloud, whose folder etags change
    /// whenever anything below them does (a cheap way to skip unchanged trees).
    pub fn server_propagates_dir_etags(&self) -> bool {
        self.owncloud.load(Ordering::Relaxed)
    }

    fn url(&self, rel: &str, dir: bool) -> String {
        let segs: Vec<&str> = self
            .base
            .iter()
            .map(String::as_str)
            .chain(rel.split('/').filter(|s| !s.is_empty()))
            .collect();
        let mut url = self.origin.clone();
        for s in &segs {
            url.push('/');
            url.extend(utf8_percent_encode(s, SEGMENT));
        }
        if dir || segs.is_empty() {
            url.push('/');
        }
        url
    }

    fn full_segments(&self, rel: &str) -> Vec<String> {
        self.base
            .iter()
            .cloned()
            .chain(rel.split('/').filter(|s| !s.is_empty()).map(String::from))
            .collect()
    }

    fn send<B: ureq::AsSendBody>(&self, req: http::Request<B>) -> Result<Response<Body>, NetError> {
        self.agent.run(req).map_err(|e| self.map_err(e))
    }

    /// PROPFIND `url` at `depth`. Redirects are not followed (the body would
    /// have to be resent); the caller sees the 3xx.
    fn propfind_raw(&self, url: &str, depth: u8) -> Result<Response<Body>, NetError> {
        let mut b = http::Request::builder()
            .method(Method::from_bytes(b"PROPFIND").expect("valid method"))
            .uri(url)
            .header("Depth", depth.to_string())
            .header("Content-Type", "application/xml; charset=utf-8");
        if let Some(a) = &self.authorization {
            b = b.header("Authorization", a);
        }
        let req = b
            .body(PROPFIND_BODY)
            .map_err(|e| NetError::Io(format!("bad request: {e}")))?;
        let req = self
            .agent
            .configure_request(req)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .build();
        self.send(req)
    }

    fn propfind(&self, rel: &str, depth: u8, dir: bool) -> Result<Vec<DavResponse>, NetError> {
        let url = self.url(rel, dir);
        let mut resp = self.propfind_raw(&url, depth)?;
        // A collection asked for without its trailing slash is often redirected to it.
        if !dir
            && resp.status().is_redirection()
            && location(&resp).is_some_and(|l| l.ends_with('/'))
        {
            resp = self.propfind_raw(&self.url(rel, true), depth)?;
        }
        let status = resp.status();
        if status != StatusCode::MULTI_STATUS {
            return Err(match status.as_u16() {
                200..=299 | 405 | 501 => NetError::Io(format!(
                    "the server does not answer WebDAV requests here (HTTP {})",
                    status.as_u16()
                )),
                _ => status_error(&resp),
            });
        }
        if !self.owncloud.load(Ordering::Relaxed) && header_is_owncloud(&resp) {
            self.owncloud.store(true, Ordering::Relaxed);
        }
        let xml = resp
            .body_mut()
            .with_config()
            .limit(MAX_PROPFIND_BODY)
            .read_to_vec()
            .map_err(|e| self.map_err(e))?;
        if !self.owncloud.load(Ordering::Relaxed) && contains(&xml, b"http://owncloud.org/ns") {
            self.owncloud.store(true, Ordering::Relaxed);
        }
        parse_multistatus(&xml)
    }

    fn map_err(&self, e: ureq::Error) -> NetError {
        use ureq::Error as E;
        match e {
            E::Timeout(t) => NetError::Offline(format!("timed out ({t})")),
            E::HostNotFound => NetError::Offline("host not found".into()),
            E::ConnectionFailed => NetError::Offline("connection failed".into()),
            E::Rustls(err) => self.tls_error(err.to_string()),
            E::Tls(msg) => NetError::Tls {
                reason: msg.to_string(),
                fingerprint: self.seen_cert.lock().take(),
            },
            E::Io(io) => {
                if let Some(err) = io.get_ref().and_then(|i| i.downcast_ref::<rustls::Error>()) {
                    return self.tls_error(err.to_string());
                }
                NetError::from(io)
            }
            E::BadUri(u) => NetError::Io(format!("bad URL: {u}")),
            other => NetError::Io(other.to_string()),
        }
    }

    fn tls_error(&self, reason: String) -> NetError {
        NetError::Tls {
            reason,
            fingerprint: self.seen_cert.lock().take(),
        }
    }

    fn entry(&self, rel: String, r: &DavResponse) -> RemoteEntry {
        RemoteEntry {
            path: rel,
            is_dir: r.is_dir,
            size: if r.is_dir { 0 } else { r.size.unwrap_or(0) },
            mtime: r.mtime,
            etag: r.etag.clone(),
        }
    }
}

impl RemoteFs for WebDav {
    fn list(&self, dir: &str) -> Result<Vec<RemoteEntry>, NetError> {
        let dir = dir.trim_matches('/');
        let responses = self.propfind(dir, 1, true)?;
        let me = nfc(&self.full_segments(dir));
        let mut out = Vec::with_capacity(responses.len());
        for (i, r) in responses.iter().enumerate() {
            let segs = href_segments(&r.href);
            let normalized = nfc(&segs);
            // The folder itself; first in practice, but a proxy may rewrite its prefix.
            if normalized == me || (i == 0 && r.is_dir && !normalized.starts_with(&me)) {
                continue;
            }
            let Some(name) = segs.last() else { continue };
            out.push(self.entry(join(dir, name), r));
        }
        Ok(out)
    }

    fn stat(&self, path: &str) -> Result<RemoteEntry, NetError> {
        let path = path.trim_matches('/');
        let responses = self.propfind(path, 0, path.is_empty())?;
        let r = responses.first().ok_or(NetError::NotFound)?;
        Ok(self.entry(path.to_string(), r))
    }

    fn read(
        &self,
        path: &str,
        range: Option<Range<u64>>,
        expect: Option<&Validator>,
        out: &mut dyn Write,
        progress: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Result<u64, NetError> {
        if let Some(r) = &range {
            if r.end <= r.start {
                return Ok(0);
            }
        }
        let url = self.url(path.trim_matches('/'), false);
        let mut b = http::Request::get(&url).header("Accept-Encoding", "identity");
        if let Some(a) = &self.authorization {
            b = b.header("Authorization", a);
        }
        if let Some(r) = &range {
            b = b.header("Range", format!("bytes={}-{}", r.start, r.end - 1));
        }
        let expect_etag = expect.and_then(|v| v.etag.as_deref());
        if let Some(etag) = expect_etag {
            b = b.header("If-Match", format!("\"{etag}\""));
        }
        let req = b
            .body(())
            .map_err(|e| NetError::Io(format!("bad request: {e}")))?;
        let mut resp = self.send(req)?;

        let status = resp.status().as_u16();
        match status {
            200 | 206 => {}
            412 | 416 => return Err(NetError::Changed),
            _ => return Err(status_error(&resp)),
        }
        check_validators(&resp, expect)?;

        // Bytes to drop before the wanted ones (a server that ignored Range),
        // and how many to deliver.
        let (mut skip, want) = match (&range, status) {
            (Some(r), 206) => {
                if let Some((start, total)) = content_range(&resp) {
                    if start != r.start {
                        return Err(NetError::Io(format!(
                            "server sent bytes from {start}, asked {}",
                            r.start
                        )));
                    }
                    if expect.is_some_and(|v| total.is_some_and(|t| t != v.size)) {
                        return Err(NetError::Changed);
                    }
                }
                (0, Some(r.end - r.start))
            }
            (Some(r), _) => (r.start, Some(r.end - r.start)),
            (None, _) => (0, None),
        };

        let mut reader = resp.body_mut().as_reader();
        let mut buf = vec![0u8; CHUNK];
        let mut written = 0u64;
        loop {
            if want.is_some_and(|w| written >= w) {
                break;
            }
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(self.map_err(ureq::Error::from(e))),
            };
            let mut chunk = &buf[..n];
            if skip > 0 {
                let drop = (skip as usize).min(chunk.len());
                skip -= drop as u64;
                chunk = &chunk[drop..];
                if chunk.is_empty() {
                    continue;
                }
            }
            if let Some(w) = want {
                let left = (w - written) as usize;
                chunk = &chunk[..chunk.len().min(left)];
            }
            out.write_all(chunk)?;
            written += chunk.len() as u64;
            if progress(written).is_break() {
                return Err(NetError::Cancelled);
            }
        }

        match (&range, want) {
            (None, _) => {
                if expect.is_some_and(|v| v.size != written) {
                    return Err(NetError::Changed);
                }
            }
            (Some(_), Some(w)) if written < w => {
                // A file shorter than the range asked for: it changed under us.
                return Err(NetError::Changed);
            }
            _ => {}
        }
        Ok(written)
    }

    fn ping(&self) -> Result<(), NetError> {
        let responses = self.propfind("", 0, true)?;
        match responses.first() {
            Some(r) if r.is_dir => Ok(()),
            Some(_) => Err(NetError::Io(
                "the URL points to a file, not a folder".into(),
            )),
            None => Err(NetError::Io("empty WebDAV answer".into())),
        }
    }
}

// ---------------------------------------------------------------------------
// HTTP helpers

fn status_error(resp: &Response<Body>) -> NetError {
    let code = resp.status().as_u16();
    match code {
        401 | 403 => NetError::Auth,
        404 | 410 => NetError::NotFound,
        412 => NetError::Changed,
        300..=399 => NetError::Io(match location(resp) {
            Some(l) => format!("the server redirects to {l}; use that URL"),
            None => format!("unexpected redirect (HTTP {code})"),
        }),
        _ => NetError::Io(format!(
            "HTTP {code} {}",
            resp.status().canonical_reason().unwrap_or("")
        )),
    }
}

fn location(resp: &Response<Body>) -> Option<&str> {
    resp.headers().get("location").and_then(|v| v.to_str().ok())
}

fn header_is_owncloud(resp: &Response<Body>) -> bool {
    resp.headers().iter().any(|(name, value)| {
        let v = value.to_str().unwrap_or("").to_ascii_lowercase();
        name.as_str().starts_with("oc-")
            || name.as_str().starts_with("x-nextcloud")
            || (name == "server" && (v.contains("nextcloud") || v.contains("owncloud")))
    })
}

/// A file that changed between listing and download, when the server did not
/// enforce `If-Match` itself (or there was no etag to send).
fn check_validators(resp: &Response<Body>, expect: Option<&Validator>) -> Result<(), NetError> {
    let Some(v) = expect else { return Ok(()) };
    let header = |n: &str| resp.headers().get(n).and_then(|h| h.to_str().ok());
    if let (Some(want), Some(got)) = (v.etag.as_deref(), header("etag")) {
        if clean_etag(got) != want {
            return Err(NetError::Changed);
        }
    } else if let (None, Some(want), Some(got)) = (
        &v.etag,
        v.mtime,
        header("last-modified").and_then(http_time),
    ) {
        if got != want {
            return Err(NetError::Changed);
        }
    }
    Ok(())
}

/// `Content-Range: bytes start-end/total` -> (start, total).
fn content_range(resp: &Response<Body>) -> Option<(u64, Option<u64>)> {
    let v = resp.headers().get("content-range")?.to_str().ok()?;
    let spec = v.trim().strip_prefix("bytes")?.trim();
    let (span, total) = spec.split_once('/')?;
    let start = span.split_once('-')?.0.trim().parse().ok()?;
    Some((start, total.trim().parse().ok()))
}

fn http_time(s: &str) -> Option<i64> {
    let t = httpdate::parse_http_date(s.trim()).ok()?;
    Some(match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    })
}

fn clean_etag(s: &str) -> String {
    let s = s.trim();
    let s = s.strip_prefix("W/").unwrap_or(s);
    s.trim_matches('"').to_string()
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

// ---------------------------------------------------------------------------
// URLs

/// `scheme://[user@]host[:port]/path?q` -> (scheme, `scheme://host[:port]`, decoded path).
fn split_url(url: &str) -> Result<(String, String, String), NetError> {
    let bad = || NetError::Io(format!("not a WebDAV URL: {url}"));
    let (scheme, rest) = url.trim().split_once("://").ok_or_else(bad)?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(bad());
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let authority = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    if authority.is_empty() {
        return Err(bad());
    }
    let path = &rest[end..];
    let path = &path[..path.find(['?', '#']).unwrap_or(path.len())];
    let path = percent_decode_str(path).decode_utf8_lossy().into_owned();
    Ok((scheme.clone(), format!("{scheme}://{authority}"), path))
}

fn segments(path: &str) -> Vec<String> {
    path.split('/')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

/// Decoded path segments of a `<href>`, which may be a full URL or a path.
fn href_segments(href: &str) -> Vec<String> {
    let path = match href.split_once("://") {
        Some((_, rest)) => rest.find('/').map(|i| &rest[i..]).unwrap_or("/"),
        None => href,
    };
    let path = &path[..path.find(['?', '#']).unwrap_or(path.len())];
    segments(&percent_decode_str(path).decode_utf8_lossy())
}

/// Servers on macOS file systems answer in NFD; compare in NFC.
fn nfc(segs: &[String]) -> Vec<String> {
    segs.iter().map(|s| s.nfc().collect()).collect()
}

// ---------------------------------------------------------------------------
// Multistatus parsing

#[derive(Debug, Default)]
struct DavResponse {
    href: String,
    is_dir: bool,
    size: Option<u64>,
    mtime: Option<i64>,
    etag: Option<String>,
}

#[derive(Default)]
struct PropStat {
    ok: bool,
    is_dir: bool,
    size: Option<u64>,
    mtime: Option<i64>,
    etag: Option<String>,
}

/// Namespace-agnostic: elements are matched by local name, since servers use
/// `d:`, `D:` or a default namespace for DAV:.
fn parse_multistatus(xml: &[u8]) -> Result<Vec<DavResponse>, NetError> {
    let mut reader = Reader::from_reader(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut stack: Vec<Vec<u8>> = Vec::new();
    let mut text = String::new();
    let mut out = Vec::new();
    let mut cur: Option<(DavResponse, bool)> = None; // (response, response-level status ok)
    let mut ps = PropStat::default();

    loop {
        let event = reader
            .read_event_into(&mut buf)
            .map_err(|e| NetError::Io(format!("bad WebDAV answer: {e}")))?;
        match event {
            Event::Start(e) => {
                let name = e.local_name().as_ref().to_vec();
                open(&name, &stack, &mut cur, &mut ps);
                stack.push(name);
                text.clear();
            }
            Event::Empty(e) => open(e.local_name().as_ref(), &stack, &mut cur, &mut ps),
            Event::Text(t) => match t.unescape() {
                Ok(s) => text.push_str(&s),
                Err(_) => text.push_str(&String::from_utf8_lossy(&t)),
            },
            Event::CData(c) => text.push_str(&String::from_utf8_lossy(&c)),
            Event::End(_) => {
                let Some(name) = stack.pop() else { continue };
                let parent = stack.last().map(Vec::as_slice).unwrap_or(b"");
                let value = text.trim();
                match name.as_slice() {
                    b"href" if parent == b"response" => {
                        if let Some((r, _)) = &mut cur {
                            r.href = value.to_string();
                        }
                    }
                    b"getcontentlength" => ps.size = value.parse().ok(),
                    b"getlastmodified" => ps.mtime = http_time(value),
                    b"getetag" if !value.is_empty() => ps.etag = Some(clean_etag(value)),
                    b"status" if parent == b"propstat" => ps.ok = status_ok(value),
                    b"status" if parent == b"response" => {
                        if let Some((_, ok)) = &mut cur {
                            *ok = status_ok(value);
                        }
                    }
                    b"propstat" => {
                        if let (true, Some((r, _))) = (ps.ok, &mut cur) {
                            r.is_dir |= ps.is_dir;
                            r.size = r.size.or(ps.size);
                            r.mtime = r.mtime.or(ps.mtime);
                            r.etag = r.etag.take().or(ps.etag.take());
                        }
                    }
                    b"response" => {
                        if let Some((r, true)) = cur.take() {
                            if !r.href.is_empty() {
                                out.push(r);
                            }
                        }
                    }
                    _ => {}
                }
                text.clear();
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    Ok(out)
}

fn open(name: &[u8], stack: &[Vec<u8>], cur: &mut Option<(DavResponse, bool)>, ps: &mut PropStat) {
    match name {
        b"response" => *cur = Some((DavResponse::default(), true)),
        // A propstat without a status element is taken as found.
        b"propstat" => {
            *ps = PropStat {
                ok: true,
                ..PropStat::default()
            }
        }
        b"collection" if stack.last().is_some_and(|p| p == b"resourcetype") => ps.is_dir = true,
        _ => {}
    }
}

/// `HTTP/1.1 200 OK` -> true.
fn status_ok(s: &str) -> bool {
    s.split_whitespace()
        .nth(1)
        .is_some_and(|c| c.starts_with('2'))
}

// ---------------------------------------------------------------------------
// TLS: webpki first, then the user's pinned leaf certificate

/// SHA-256 of a DER certificate, as `AB:CD:…`.
pub fn cert_fingerprint(der: &[u8]) -> String {
    let digest = Sha256::digest(der);
    digest
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

fn same_fingerprint(a: &str, b: &str) -> bool {
    let norm = |s: &str| {
        s.chars()
            .filter(|c| c.is_ascii_hexdigit())
            .collect::<String>()
            .to_ascii_uppercase()
    };
    let a = norm(a);
    !a.is_empty() && a == norm(b)
}

#[derive(Debug)]
struct PinVerifier {
    webpki: Arc<WebPkiServerVerifier>,
    pin: Option<String>,
    seen: Arc<Mutex<Option<String>>>,
    algs: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        match self.webpki.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        ) {
            Ok(v) => Ok(v),
            Err(err) => {
                let fp = cert_fingerprint(end_entity.as_ref());
                if self
                    .pin
                    .as_deref()
                    .is_some_and(|p| same_fingerprint(p, &fp))
                {
                    return Ok(ServerCertVerified::assertion());
                }
                log::info!("webdav: certificate refused ({err}), fingerprint {fp}");
                *self.seen.lock() = Some(fp);
                Err(err)
            }
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.algs.supported_schemes()
    }
}

/// TLS connector in the shape of ureq's own `RustlsConnector`, with
/// [`PinVerifier`]. It also wraps plain connections, to apply [`IDLE_TIMEOUT`].
struct PinnedTls {
    config: Arc<ClientConfig>,
}

impl PinnedTls {
    fn new(pin: Option<String>, seen: Arc<Mutex<Option<String>>>) -> Result<Self, NetError> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let roots = Arc::new(RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        });
        let webpki = WebPkiServerVerifier::builder_with_provider(roots, provider.clone())
            .build()
            .map_err(|e| NetError::Io(format!("TLS setup: {e}")))?;
        let verifier = PinVerifier {
            webpki,
            pin: pin.filter(|p| !p.trim().is_empty()),
            seen,
            algs: provider.signature_verification_algorithms,
        };
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| NetError::Io(format!("TLS setup: {e}")))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();
        Ok(PinnedTls {
            config: Arc::new(config),
        })
    }
}

impl fmt::Debug for PinnedTls {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PinnedTls").finish()
    }
}

impl<In: Transport> Connector<In> for PinnedTls {
    type Out = Idle<Either<In, TlsTransport>>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        let Some(transport) = chained else {
            return Ok(None);
        };
        if !details.needs_tls() || transport.is_tls() {
            return Ok(Some(Idle(Either::A(transport))));
        }
        let host = details
            .uri
            .host()
            .ok_or(ureq::Error::Tls("URL without a host"))?;
        let host = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        let name =
            ServerName::try_from(host).map_err(|_| ureq::Error::Tls("invalid server name"))?;
        let conn = ClientConnection::new(self.config.clone(), name)?;
        let stream = StreamOwned {
            conn,
            sock: TransportAdapter::new(transport.boxed()),
        };
        let buffers = LazyBuffers::new(
            details.config.input_buffer_size(),
            details.config.output_buffer_size(),
        );
        Ok(Some(Idle(Either::B(TlsTransport { buffers, stream }))))
    }
}

struct TlsTransport {
    buffers: LazyBuffers,
    stream: StreamOwned<ClientConnection, TransportAdapter>,
}

impl Transport for TlsTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        self.stream.get_mut().set_timeout(timeout);
        let output = &self.buffers.output()[..amount];
        self.stream.write_all(output)?;
        Ok(())
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        self.stream.get_mut().set_timeout(timeout);
        let input = self.buffers.input_append_buf();
        let amount = self.stream.read(input)?;
        self.buffers.input_appended(amount);
        Ok(amount > 0)
    }

    fn is_open(&mut self) -> bool {
        self.stream.get_mut().get_mut().is_open()
    }

    fn is_tls(&self) -> bool {
        true
    }
}

impl fmt::Debug for TlsTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsTransport").finish()
    }
}

/// Caps every socket wait at [`IDLE_TIMEOUT`]: big downloads have no overall
/// deadline, but a stalled server still fails.
#[derive(Debug)]
struct Idle<T>(T);

fn cap(t: NextTimeout) -> NextTimeout {
    let after = match t.after {
        UreqDuration::Exact(d) if d <= IDLE_TIMEOUT => t.after,
        _ => UreqDuration::Exact(IDLE_TIMEOUT),
    };
    NextTimeout {
        after,
        reason: t.reason,
    }
}

impl<T: Transport> Transport for Idle<T> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.0.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        self.0.transmit_output(amount, cap(timeout))
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        self.0.await_input(cap(timeout))
    }

    fn is_open(&mut self) -> bool {
        self.0.is_open()
    }

    fn is_tls(&self) -> bool {
        self.0.is_tls()
    }
}
