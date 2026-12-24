//! SFTP backend: russh + russh-sftp behind a blocking API.
//!
//! One worker thread per source runs a current-thread tokio runtime that owns
//! the SSH connection. The blocking methods send jobs to it and wait for the
//! reply, so tokio never leaves this file.

use std::future::Future;
use std::io::{SeekFrom, Write};
use std::ops::{ControlFlow, Range};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use russh::client;
use russh::keys::{HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::{FileAttributes, FileType, StatusCode};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::mpsc;

use crate::backend::join;
use crate::source::parse_sftp_url;
use crate::{Auth, NetError, RemoteEntry, RemoteFs, SourceConfig, Validator};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Auth plus opening the SFTP subsystem.
const SETUP_TIMEOUT: Duration = Duration::from_secs(20);
const KEEPALIVE: Duration = Duration::from_secs(15);
const CHUNK: usize = 64 * 1024;

type BoxFut = Pin<Box<dyn Future<Output = ()> + Send>>;
type Job = Box<dyn FnOnce(Arc<Inner>) -> BoxFut + Send>;

pub struct Sftp {
    jobs: mpsc::UnboundedSender<Job>,
    root: String,
}

impl Sftp {
    /// Connects, authenticates and checks that the root is a folder.
    pub fn connect(cfg: &SourceConfig, secret: Option<&str>) -> Result<Self, NetError> {
        let inner = Arc::new(Inner::new(cfg, secret)?);
        let root = inner.root.clone();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| NetError::Io(format!("sftp runtime: {e}")))?;
        let (jobs, mut rx) = mpsc::unbounded_channel::<Job>();
        std::thread::Builder::new()
            .name("sftp".into())
            .spawn(move || {
                rt.block_on(async move {
                    while let Some(job) = rx.recv().await {
                        tokio::spawn(job(inner.clone()));
                    }
                    // Dropping the last Sftp ends the loop; the connection
                    // goes with the runtime.
                })
            })
            .map_err(|e| NetError::Io(format!("sftp thread: {e}")))?;
        let sftp = Sftp { jobs, root };
        sftp.ping()?;
        Ok(sftp)
    }

    fn submit<F, Fut>(&self, f: F) -> Result<(), NetError>
    where
        F: FnOnce(Arc<Inner>) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let job: Job = Box::new(move |inner| Box::pin(f(inner)));
        self.jobs.send(job).map_err(|_| stopped())
    }

    /// Runs `op` on the session (reconnecting once if it died) and waits.
    fn call<T, F, Fut>(&self, op: F) -> Result<T, NetError>
    where
        T: Send + 'static,
        F: Fn(Arc<SftpSession>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, NetError>> + Send,
    {
        let (tx, rx) = std::sync::mpsc::channel();
        self.submit(move |inner| async move {
            let _ = tx.send(inner.with_session(op).await);
        })?;
        rx.recv().map_err(|_| stopped())?
    }
}

/// The server's host key fingerprint, without authenticating. For the
/// first-use panel that asks the user to accept it.
pub fn probe_host_key(cfg: &SourceConfig) -> Result<String, NetError> {
    let url = parse_sftp_url(&cfg.url).ok_or_else(|| bad_url(&cfg.url))?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| NetError::Io(format!("sftp runtime: {e}")))?;
    match rt.block_on(handshake(&url.host, url.port, HostCheck::Probe)) {
        Err(NetError::HostKeyUnknown { fingerprint }) => Ok(fingerprint),
        Err(e) => Err(e),
        Ok(_) => Err(NetError::Io("host key probe: no key seen".into())),
    }
}

impl RemoteFs for Sftp {
    fn list(&self, dir: &str) -> Result<Vec<RemoteEntry>, NetError> {
        let dir = dir.trim_matches('/').to_string();
        let full = self.remote(&dir);
        self.call(move |s| {
            let (dir, full) = (dir.clone(), full.clone());
            async move {
                let rd = s
                    .read_dir(full.as_str())
                    .await
                    .map_err(|e| sftp_err(e, &full))?;
                let mut out = Vec::new();
                for e in rd {
                    let name = e.file_name().to_string();
                    if name == "." || name == ".." {
                        continue;
                    }
                    let mut attrs = e.metadata();
                    if matches!(e.file_type(), FileType::Symlink) {
                        match s.metadata(e.path()).await {
                            Ok(target) => attrs = target,
                            Err(err) => {
                                log::debug!("sftp: skipping broken link {name}: {err}");
                                continue;
                            }
                        }
                    }
                    out.push(entry(join(&dir, &name), &attrs));
                }
                Ok(out)
            }
        })
    }

    fn stat(&self, path: &str) -> Result<RemoteEntry, NetError> {
        let rel = path.trim_matches('/').to_string();
        let full = self.remote(&rel);
        self.call(move |s| {
            let (rel, full) = (rel.clone(), full.clone());
            async move {
                let m = s
                    .metadata(full.as_str())
                    .await
                    .map_err(|e| sftp_err(e, &full))?;
                Ok(entry(rel, &m))
            }
        })
    }

    fn read(
        &self,
        path: &str,
        range: Option<Range<u64>>,
        expect: Option<&Validator>,
        out: &mut dyn Write,
        progress: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Result<u64, NetError> {
        let full = self.remote(path.trim_matches('/'));
        let expect = expect.cloned();
        // Small bound: the worker stays at most a few chunks ahead.
        let (tx, mut rx) = mpsc::channel::<Chunk>(4);
        self.submit(move |inner| read_task(inner, full, range, expect, tx))?;
        let mut written = 0u64;
        loop {
            match rx.blocking_recv() {
                Some(Chunk::Data(buf)) => {
                    out.write_all(&buf)
                        .map_err(|e| NetError::Io(format!("write: {e}")))?;
                    written += buf.len() as u64;
                    if progress(written).is_break() {
                        // Dropping `rx` stops the worker at its next send.
                        return Err(NetError::Cancelled);
                    }
                }
                Some(Chunk::Done) => return Ok(written),
                Some(Chunk::Err(e)) => return Err(e),
                None => return Err(stopped()),
            }
        }
    }

    fn ping(&self) -> Result<(), NetError> {
        let root = self.remote("");
        self.call(move |s| {
            let root = root.clone();
            async move {
                let m = s
                    .metadata(root.as_str())
                    .await
                    .map_err(|e| sftp_err(e, &root))?;
                if matches!(m.file_type(), FileType::Dir) {
                    Ok(())
                } else {
                    Err(NetError::Io(format!("{root} is not a folder")))
                }
            }
        })
    }

    fn exec(&self, command: &str, timeout: Duration) -> Result<(i32, String), NetError> {
        let command = command.to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        self.submit(move |inner| async move {
            let r = tokio::time::timeout(timeout, inner.exec(command))
                .await
                .unwrap_or_else(|_| Err(NetError::Offline("the command timed out".into())));
            let _ = tx.send(r);
        })?;
        rx.recv().map_err(|_| stopped())?
    }
}

impl Sftp {
    /// The folder this connection is rooted at, as the server spells it.
    pub fn root(&self) -> &str {
        &self.root
    }

    fn remote(&self, rel: &str) -> String {
        remote_path(&self.root, rel)
    }
}

enum Chunk {
    Data(Vec<u8>),
    Done,
    Err(NetError),
}

async fn read_task(
    inner: Arc<Inner>,
    full: String,
    range: Option<Range<u64>>,
    expect: Option<Validator>,
    tx: mpsc::Sender<Chunk>,
) {
    let opened = inner
        .with_session(|s| {
            let full = full.clone();
            async move {
                let f = s
                    .open(full.as_str())
                    .await
                    .map_err(|e| sftp_err(e, &full))?;
                let m = f.metadata().await.map_err(|e| sftp_err(e, &full))?;
                Ok((f, m))
            }
        })
        .await;
    let (mut file, meta) = match opened {
        Ok(v) => v,
        Err(e) => {
            let _ = tx.send(Chunk::Err(e)).await;
            return;
        }
    };
    let size = meta.len();
    let mtime = meta.mtime.map(i64::from);
    if let Some(e) = &expect {
        if size != e.size || (e.mtime.is_some() && mtime != e.mtime) {
            let _ = tx.send(Chunk::Err(NetError::Changed)).await;
            return;
        }
    }
    let (start, end) = match &range {
        Some(r) => (r.start, r.end),
        None => (0, u64::MAX),
    };
    if start > 0 {
        if let Err(e) = file.seek(SeekFrom::Start(start)).await {
            let _ = tx
                .send(Chunk::Err(NetError::Offline(format!("{full}: {e}"))))
                .await;
            return;
        }
    }
    let mut pos = start;
    let mut total = 0u64;
    while pos < end {
        let want = CHUNK.min((end - pos).min(usize::MAX as u64) as usize);
        let mut buf = vec![0u8; want];
        let mut n = 0;
        while n < want {
            match file.read(&mut buf[n..]).await {
                Ok(0) => break,
                Ok(k) => n += k,
                Err(e) => {
                    let _ = tx
                        .send(Chunk::Err(NetError::Offline(format!("{full}: {e}"))))
                        .await;
                    return;
                }
            }
        }
        if n == 0 {
            break;
        }
        buf.truncate(n);
        pos += n as u64;
        total += n as u64;
        if tx.send(Chunk::Data(buf)).await.is_err() {
            return; // cancelled
        }
        if n < want {
            break; // EOF
        }
    }
    let last = if range.is_none() && total != size {
        Chunk::Err(NetError::Changed)
    } else {
        Chunk::Done
    };
    let _ = tx.send(last).await;
}

struct Conn {
    handle: client::Handle<Client>,
    sftp: Arc<SftpSession>,
}

struct Inner {
    host: String,
    port: u16,
    user: String,
    root: String,
    auth: Auth,
    key_path: Option<String>,
    host_key: Option<String>,
    secret: Option<String>,
    conn: tokio::sync::Mutex<Option<Conn>>,
}

impl Inner {
    fn new(cfg: &SourceConfig, secret: Option<&str>) -> Result<Self, NetError> {
        let url = parse_sftp_url(&cfg.url).ok_or_else(|| bad_url(&cfg.url))?;
        let user = if !cfg.username.is_empty() {
            cfg.username.clone()
        } else {
            url.user
                .clone()
                .filter(|u| !u.is_empty())
                .ok_or_else(|| NetError::Io("no SSH user".into()))?
        };
        Ok(Inner {
            host: url.host,
            port: url.port,
            user,
            root: root_of(&url.path),
            auth: cfg.auth,
            key_path: cfg.key_path.clone(),
            host_key: cfg.host_key.clone(),
            secret: secret.map(str::to_string),
            conn: tokio::sync::Mutex::new(None),
        })
    }

    /// The live session, connecting if there is none. `true` when fresh.
    async fn session(&self) -> Result<(Arc<SftpSession>, bool), NetError> {
        let mut g = self.conn.lock().await;
        if let Some(c) = g.as_ref() {
            if !c.handle.is_closed() {
                return Ok((c.sftp.clone(), false));
            }
        }
        *g = None;
        let c = self.establish().await?;
        let s = c.sftp.clone();
        *g = Some(c);
        Ok((s, true))
    }

    /// Run `command` in a session channel of the live connection.
    async fn exec(&self, command: String) -> Result<(i32, String), NetError> {
        /// Output kept: the tail, which is where an error lands.
        const KEEP: usize = 8 * 1024;
        self.session().await?;
        let mut ch = {
            let g = self.conn.lock().await;
            let c = g.as_ref().ok_or_else(stopped)?;
            c.handle.channel_open_session().await.map_err(ssh_err)?
        };
        ch.exec(true, command).await.map_err(ssh_err)?;
        let mut out: Vec<u8> = Vec::new();
        let mut status: Option<u32> = None;
        while let Some(msg) = ch.wait().await {
            match msg {
                russh::ChannelMsg::Data { data } | russh::ChannelMsg::ExtendedData { data, .. } => {
                    out.extend_from_slice(&data);
                    if out.len() > KEEP * 2 {
                        out.drain(..out.len() - KEEP);
                    }
                }
                russh::ChannelMsg::ExitStatus { exit_status } => status = Some(exit_status),
                russh::ChannelMsg::Close => break,
                _ => {}
            }
        }
        if out.len() > KEEP {
            out.drain(..out.len() - KEEP);
        }
        let text = String::from_utf8_lossy(&out).into_owned();
        Ok((status.map(|s| s as i32).unwrap_or(-1), text))
    }

    async fn drop_session(&self, stale: &Arc<SftpSession>) {
        let mut g = self.conn.lock().await;
        if g.as_ref().is_some_and(|c| Arc::ptr_eq(&c.sftp, stale)) {
            *g = None;
        }
    }

    /// Runs `op`; if an old session turns out dead, reconnects once and retries.
    async fn with_session<T, F, Fut>(&self, op: F) -> Result<T, NetError>
    where
        F: Fn(Arc<SftpSession>) -> Fut,
        Fut: Future<Output = Result<T, NetError>>,
    {
        let (s, fresh) = self.session().await?;
        match op(s.clone()).await {
            Err(NetError::Offline(why)) if !fresh => {
                log::info!("sftp {}: session lost ({why}), reconnecting", self.host);
                self.drop_session(&s).await;
                let (s, _) = self.session().await?;
                op(s).await
            }
            r => r,
        }
    }

    async fn establish(&self) -> Result<Conn, NetError> {
        let check = HostCheck::Verify {
            expected: self.host_key.clone(),
        };
        let mut handle = handshake(&self.host, self.port, check).await?;
        let setup = async {
            self.authenticate(&mut handle).await?;
            let ch = handle.channel_open_session().await.map_err(ssh_err)?;
            ch.request_subsystem(true, "sftp").await.map_err(ssh_err)?;
            let sftp = SftpSession::new(ch.into_stream())
                .await
                .map_err(|e| sftp_err(e, "sftp init"))?;
            Ok::<_, NetError>(sftp)
        };
        let sftp = tokio::time::timeout(SETUP_TIMEOUT, setup)
            .await
            .map_err(|_| NetError::Offline(format!("{}: SSH setup timed out", self.host)))??;
        Ok(Conn {
            handle,
            sftp: Arc::new(sftp),
        })
    }

    async fn authenticate(&self, handle: &mut client::Handle<Client>) -> Result<(), NetError> {
        let user = self.user.clone();
        let res = match self.auth {
            Auth::None => handle.authenticate_none(user).await.map_err(ssh_err)?,
            Auth::Password => {
                let pw = self.secret.clone().ok_or(NetError::Auth)?;
                handle
                    .authenticate_password(user, pw)
                    .await
                    .map_err(ssh_err)?
            }
            Auth::Key => {
                let key = self.load_key()?;
                let hash = rsa_hash(handle, key.algorithm().is_rsa()).await;
                let key = PrivateKeyWithHashAlg::new(Arc::new(key), hash);
                handle
                    .authenticate_publickey(user, key)
                    .await
                    .map_err(ssh_err)?
            }
            Auth::Agent => return agent::authenticate(handle, &user).await,
        };
        if res.success() {
            Ok(())
        } else {
            Err(NetError::Auth)
        }
    }

    fn load_key(&self) -> Result<PrivateKey, NetError> {
        let path = self.key_path.as_deref().filter(|p| !p.is_empty());
        let path = expand_home(path.ok_or_else(|| NetError::Io("no SSH key file set".into()))?);
        russh::keys::load_secret_key(&path, self.secret.as_deref()).map_err(|e| match e {
            russh::keys::Error::IO(e) => NetError::Io(format!("{path}: {e}")),
            // Missing or wrong passphrase.
            russh::keys::Error::KeyIsEncrypted => NetError::Auth,
            e if self.secret.is_some() => {
                log::warn!("sftp: cannot load {path}: {e}");
                NetError::Auth
            }
            e => NetError::Io(format!("{path}: {e}")),
        })
    }
}

/// Which RSA signature hash to use; `None` is legacy ssh-rsa (SHA-1).
async fn rsa_hash(handle: &client::Handle<Client>, is_rsa: bool) -> Option<HashAlg> {
    if !is_rsa {
        return None;
    }
    handle
        .best_supported_rsa_hash()
        .await
        .ok()
        .flatten()
        .flatten()
}

mod agent {
    #[allow(unused_imports)] // the Android build uses only a stub
    use super::*;

    pub(super) async fn authenticate(
        handle: &mut client::Handle<Client>,
        user: &str,
    ) -> Result<(), NetError> {
        imp(handle, user).await
    }

    #[cfg(any(windows, all(unix, not(target_os = "android"))))]
    async fn imp(handle: &mut client::Handle<Client>, user: &str) -> Result<(), NetError> {
        use russh::keys::agent::AgentIdentity;
        use russh::AgentAuthError;

        let mut agent = connect().await?;
        let ids = agent
            .request_identities()
            .await
            .map_err(|e| NetError::Io(format!("ssh agent: {e}")))?;
        for id in ids {
            let AgentIdentity::PublicKey { key, .. } = id else {
                continue;
            };
            let hash = rsa_hash(handle, key.algorithm().is_rsa()).await;
            match handle
                .authenticate_publickey_with(user, key, hash, &mut agent)
                .await
            {
                Ok(r) if r.success() => return Ok(()),
                Ok(_) => {}
                Err(AgentAuthError::Send(e)) => return Err(NetError::Offline(e.to_string())),
                Err(e) => log::debug!("sftp: agent key refused: {e}"),
            }
        }
        Err(NetError::Auth)
    }

    #[cfg(any(windows, all(unix, not(target_os = "android"))))]
    type Agent = russh::keys::agent::client::AgentClient<
        Box<dyn russh::keys::agent::client::AgentStream + Send + Unpin + 'static>,
    >;

    #[cfg(all(unix, not(target_os = "android")))]
    async fn connect() -> Result<Agent, NetError> {
        use russh::keys::agent::client::AgentClient;
        AgentClient::connect_env()
            .await
            .map(|a| a.dynamic())
            .map_err(|e| NetError::Io(format!("ssh agent: {e}")))
    }

    #[cfg(windows)]
    async fn connect() -> Result<Agent, NetError> {
        use russh::keys::agent::client::AgentClient;
        // The OpenSSH agent service first, then Pageant.
        match AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent").await {
            Ok(a) => Ok(a.dynamic()),
            Err(_) => AgentClient::connect_pageant()
                .await
                .map(|a| a.dynamic())
                .map_err(|e| NetError::Io(format!("ssh agent: {e}"))),
        }
    }

    #[cfg(not(any(windows, all(unix, not(target_os = "android")))))]
    async fn imp(_: &mut client::Handle<Client>, _: &str) -> Result<(), NetError> {
        Err(NetError::Io(
            "ssh agent not supported on this platform".into(),
        ))
    }
}

enum HostCheck {
    /// Record the key and stop.
    Probe,
    Verify {
        expected: Option<String>,
    },
}

struct Client {
    host: String,
    port: u16,
    check: HostCheck,
    seen: Arc<Mutex<Option<String>>>,
    verdict: Arc<Mutex<Option<NetError>>>,
}

impl client::Handler for Client {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let (fp, plain) = match key {
            PublicKeyOrCertificate::PublicKey { key, .. } => (
                format!(
                    "{} {}",
                    key.algorithm().as_str(),
                    key.fingerprint(HashAlg::Sha256)
                ),
                Some(key),
            ),
            PublicKeyOrCertificate::Certificate(cert) => {
                let k = cert.public_key();
                (
                    format!(
                        "{} {}",
                        k.algorithm().as_str(),
                        k.fingerprint(HashAlg::Sha256)
                    ),
                    None,
                )
            }
        };
        *self.seen.lock() = Some(fp.clone());
        let expected = match &self.check {
            HostCheck::Probe => return Ok(false),
            HostCheck::Verify { expected } => expected,
        };
        let verdict = match expected {
            Some(e) if same_key(e, &fp) => return Ok(true),
            Some(e) => NetError::HostKeyMismatch {
                expected: e.clone(),
                got: fp,
            },
            None => {
                let known = plain.is_some_and(|k| {
                    matches!(
                        russh::keys::check_known_hosts(&self.host, self.port, k),
                        Ok(true)
                    )
                });
                if known {
                    return Ok(true);
                }
                NetError::HostKeyUnknown { fingerprint: fp }
            }
        };
        *self.verdict.lock() = Some(verdict);
        Ok(false)
    }
}

/// TCP + key exchange + host key check. A probe always ends in
/// `HostKeyUnknown` carrying the fingerprint.
async fn handshake(
    host: &str,
    port: u16,
    check: HostCheck,
) -> Result<client::Handle<Client>, NetError> {
    let seen = Arc::new(Mutex::new(None));
    let verdict = Arc::new(Mutex::new(None));
    let probe = matches!(check, HostCheck::Probe);
    let handler = Client {
        host: host.to_string(),
        port,
        check,
        seen: seen.clone(),
        verdict: verdict.clone(),
    };
    let mut config = client::Config::default();
    config.keepalive_interval = Some(KEEPALIVE);
    config.keepalive_max = 3;
    config.inactivity_timeout = None;
    let config = Arc::new(config);
    match tokio::time::timeout(
        CONNECT_TIMEOUT,
        client::connect(config, (host, port), handler),
    )
    .await
    {
        Err(_) => Err(NetError::Offline(format!(
            "{host}:{port}: connection timed out"
        ))),
        Ok(Ok(h)) => Ok(h),
        Ok(Err(e)) => {
            if let Some(v) = verdict.lock().take() {
                return Err(v);
            }
            if probe {
                if let Some(fingerprint) = seen.lock().take() {
                    return Err(NetError::HostKeyUnknown { fingerprint });
                }
            }
            Err(NetError::Offline(format!("{host}:{port}: {e}")))
        }
    }
}

/// Compares fingerprints by the hash, so a stored value with or without the
/// algorithm prefix both match.
fn same_key(expected: &str, got: &str) -> bool {
    let hash = |s: &str| s.split_whitespace().last().unwrap_or("").to_string();
    !expected.trim().is_empty() && hash(expected) == hash(got)
}

fn entry(path: String, m: &FileAttributes) -> RemoteEntry {
    let is_dir = matches!(m.file_type(), FileType::Dir);
    RemoteEntry {
        path,
        is_dir,
        size: if is_dir { 0 } else { m.len() },
        mtime: m.mtime.map(i64::from),
        etag: None,
    }
}

/// The URL path as the remote root. `/~` and `/~/x` are relative to the
/// login folder, which is where an SFTP session starts.
fn root_of(path: &str) -> String {
    if path == "/~" || path == "/~/" {
        return ".".into();
    }
    if let Some(r) = path.strip_prefix("/~/") {
        return r.trim_end_matches('/').to_string();
    }
    let t = path.trim_end_matches('/');
    if t.is_empty() {
        "/".into()
    } else {
        t.to_string()
    }
}

fn remote_path(root: &str, rel: &str) -> String {
    let rel = rel.trim_matches('/');
    if rel.is_empty() {
        root.to_string()
    } else if root == "/" {
        format!("/{rel}")
    } else {
        format!("{root}/{rel}")
    }
}

fn expand_home(path: &str) -> String {
    let rest = match path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        Some(r) => r,
        None if path == "~" => "",
        None => return path.to_string(),
    };
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    match home {
        Some(h) => std::path::Path::new(&h)
            .join(rest)
            .to_string_lossy()
            .into_owned(),
        None => path.to_string(),
    }
}

fn sftp_err(e: SftpError, what: &str) -> NetError {
    match e {
        SftpError::Status(s) => match s.status_code {
            StatusCode::NoSuchFile => NetError::NotFound,
            StatusCode::NoConnection | StatusCode::ConnectionLost => {
                NetError::Offline(format!("{what}: {}", s.status_code))
            }
            StatusCode::PermissionDenied => NetError::Io(format!("{what}: permission denied")),
            code => NetError::Io(format!("{what}: {code} {}", s.error_message)),
        },
        // The channel or the connection under it is gone, or stalled.
        SftpError::IO(_) | SftpError::Timeout | SftpError::UnexpectedBehavior(_) => {
            NetError::Offline(format!("{what}: {e}"))
        }
        e => NetError::Io(format!("{what}: {e}")),
    }
}

fn ssh_err(e: russh::Error) -> NetError {
    NetError::Offline(e.to_string())
}

fn bad_url(url: &str) -> NetError {
    NetError::Io(format!("not an sftp:// URL: {url}"))
}

fn stopped() -> NetError {
    NetError::Offline("sftp worker stopped".into())
}
