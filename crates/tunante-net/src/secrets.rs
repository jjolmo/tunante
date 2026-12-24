//! Where a source's password or key passphrase is kept.
//!
//! Desktop: the OS keyring. On Linux that is the Secret Service, spoken to
//! over the zbus 5 already in the tree (keyring's own Linux backend would
//! link a second zbus). Windows and macOS go through the `keyring` crate.
//! Without a keyring (no Secret Service daemon on a bare phone image), a
//! mode-0600 JSON file next to the database. Android stores nothing here:
//! Kotlin holds secrets in the Keystore and hands them over at start.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;

use parking_lot::Mutex;

static DIR: OnceLock<PathBuf> = OnceLock::new();
/// Secrets handed over for this process only (Android, or "ask on connect").
static MEMORY: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

const SERVICE: &str = "tunante-net";

/// Where the fallback file goes: the database's directory.
pub fn set_dir(dir: impl Into<PathBuf>) {
    let _ = DIR.set(dir.into());
}

fn memory() -> &'static Mutex<HashMap<String, String>> {
    MEMORY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Keep a secret in memory for this process (Android's hand-over).
pub fn set_in_memory(source_id: &str, secret: &str) {
    memory()
        .lock()
        .insert(source_id.to_string(), secret.to_string());
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoredIn {
    Keyring,
    File,
}

/// Store a secret durably. Returns where it went.
pub fn store(source_id: &str, secret: &str) -> Result<StoredIn, String> {
    set_in_memory(source_id, secret);
    if keyring_store(source_id, secret).is_ok() {
        let _ = file_remove(source_id);
        return Ok(StoredIn::Keyring);
    }
    file_store(source_id, secret).map(|_| StoredIn::File)
}

/// Whether a durable store other than the file is available.
pub fn keyring_available() -> bool {
    keyring_probe()
}

pub fn load(source_id: &str) -> Option<String> {
    if let Some(s) = memory().lock().get(source_id) {
        return Some(s.clone());
    }
    let found = keyring_load(source_id).or_else(|| file_load(source_id));
    if let Some(s) = &found {
        memory().lock().insert(source_id.to_string(), s.clone());
    }
    found
}

pub fn delete(source_id: &str) {
    memory().lock().remove(source_id);
    keyring_delete(source_id);
    let _ = file_remove(source_id);
}

// ---- file fallback ----

fn file_path() -> Option<PathBuf> {
    DIR.get().map(|d| d.join("net-secrets.json"))
}

fn file_read() -> HashMap<String, String> {
    file_path()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn file_write(map: &HashMap<String, String>) -> Result<(), String> {
    let path = file_path().ok_or("no data directory")?;
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec(map).map_err(|e| e.to_string())?;
    {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp).map_err(|e| e.to_string())?;
        f.write_all(&data).map_err(|e| e.to_string())?;
    }
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

fn file_store(id: &str, secret: &str) -> Result<(), String> {
    let mut m = file_read();
    m.insert(id.to_string(), secret.to_string());
    file_write(&m)
}

fn file_load(id: &str) -> Option<String> {
    file_read().get(id).cloned()
}

fn file_remove(id: &str) -> Result<(), String> {
    let mut m = file_read();
    if m.remove(id).is_some() {
        file_write(&m)?;
    }
    Ok(())
}

// ---- Linux: Secret Service over zbus ----

#[cfg(all(target_os = "linux", feature = "keyring"))]
mod ss {
    use std::collections::HashMap;
    use zbus::blocking::Connection;
    use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

    const DEST: &str = "org.freedesktop.secrets";
    const PATH: &str = "/org/freedesktop/secrets";

    type Secret = (OwnedObjectPath, Vec<u8>, Vec<u8>, String);

    fn session(conn: &Connection) -> zbus::Result<OwnedObjectPath> {
        let reply = conn.call_method(
            Some(DEST),
            PATH,
            Some("org.freedesktop.Secret.Service"),
            "OpenSession",
            &("plain", Value::from("")),
        )?;
        let (_out, path): (OwnedValue, OwnedObjectPath) = reply.body().deserialize()?;
        Ok(path)
    }

    fn attrs(id: &str) -> HashMap<&str, &str> {
        HashMap::from([("service", super::SERVICE), ("source", id)])
    }

    fn find(conn: &Connection, id: &str) -> zbus::Result<Option<OwnedObjectPath>> {
        let reply = conn.call_method(
            Some(DEST),
            PATH,
            Some("org.freedesktop.Secret.Service"),
            "SearchItems",
            &(attrs(id),),
        )?;
        let (unlocked, locked): (Vec<OwnedObjectPath>, Vec<OwnedObjectPath>) =
            reply.body().deserialize()?;
        if let Some(p) = unlocked.into_iter().next() {
            return Ok(Some(p));
        }
        if let Some(p) = locked.into_iter().next() {
            // Unlocking may need a prompt; only take it when it needs none.
            let reply = conn.call_method(
                Some(DEST),
                PATH,
                Some("org.freedesktop.Secret.Service"),
                "Unlock",
                &(vec![p.clone()],),
            )?;
            let (done, _prompt): (Vec<OwnedObjectPath>, OwnedObjectPath) =
                reply.body().deserialize()?;
            return Ok(done.into_iter().next());
        }
        Ok(None)
    }

    pub fn probe() -> bool {
        Connection::session()
            .ok()
            .map(|c| session(&c).is_ok())
            .unwrap_or(false)
    }

    pub fn store(id: &str, secret: &str) -> zbus::Result<()> {
        let conn = Connection::session()?;
        let sess = session(&conn)?;
        let mut props: HashMap<&str, Value> = HashMap::new();
        props.insert(
            "org.freedesktop.Secret.Item.Label",
            Value::from(format!("Tunante: {id}")),
        );
        props.insert(
            "org.freedesktop.Secret.Item.Attributes",
            Value::from(attrs(id)),
        );
        let secret: (ObjectPath, Vec<u8>, Vec<u8>, &str) = (
            sess.as_ref(),
            Vec::new(),
            secret.as_bytes().to_vec(),
            "text/plain",
        );
        let reply = conn.call_method(
            Some(DEST),
            "/org/freedesktop/secrets/aliases/default",
            Some("org.freedesktop.Secret.Collection"),
            "CreateItem",
            &(props, secret, true),
        )?;
        let (_item, prompt): (OwnedObjectPath, OwnedObjectPath) = reply.body().deserialize()?;
        if prompt.as_str() != "/" {
            return Err(zbus::Error::Failure("the keyring wants a prompt".into()));
        }
        Ok(())
    }

    pub fn load(id: &str) -> Option<String> {
        let conn = Connection::session().ok()?;
        let sess = session(&conn).ok()?;
        let item = find(&conn, id).ok()??;
        let reply = conn
            .call_method(
                Some(DEST),
                item.as_str(),
                Some("org.freedesktop.Secret.Item"),
                "GetSecret",
                &(sess,),
            )
            .ok()?;
        let s: Secret = reply.body().deserialize().ok()?;
        String::from_utf8(s.2).ok()
    }

    pub fn delete(id: &str) {
        let Ok(conn) = Connection::session() else {
            return;
        };
        if let Ok(Some(item)) = find(&conn, id) {
            let _ = conn.call_method(
                Some(DEST),
                item.as_str(),
                Some("org.freedesktop.Secret.Item"),
                "Delete",
                &(),
            );
        }
    }
}

#[cfg(all(target_os = "linux", feature = "keyring"))]
fn keyring_probe() -> bool {
    ss::probe()
}
#[cfg(all(target_os = "linux", feature = "keyring"))]
fn keyring_store(id: &str, s: &str) -> Result<(), String> {
    ss::store(id, s).map_err(|e| e.to_string())
}
#[cfg(all(target_os = "linux", feature = "keyring"))]
fn keyring_load(id: &str) -> Option<String> {
    ss::load(id)
}
#[cfg(all(target_os = "linux", feature = "keyring"))]
fn keyring_delete(id: &str) {
    ss::delete(id)
}

// ---- Windows / macOS: keyring crate ----

#[cfg(all(any(windows, target_os = "macos"), feature = "keyring"))]
fn entry(id: &str) -> Option<keyring::Entry> {
    keyring::Entry::new(SERVICE, id).ok()
}
#[cfg(all(any(windows, target_os = "macos"), feature = "keyring"))]
fn keyring_probe() -> bool {
    true
}
#[cfg(all(any(windows, target_os = "macos"), feature = "keyring"))]
fn keyring_store(id: &str, s: &str) -> Result<(), String> {
    entry(id)
        .ok_or("keyring unavailable")?
        .set_password(s)
        .map_err(|e| e.to_string())
}
#[cfg(all(any(windows, target_os = "macos"), feature = "keyring"))]
fn keyring_load(id: &str) -> Option<String> {
    entry(id)?.get_password().ok()
}
#[cfg(all(any(windows, target_os = "macos"), feature = "keyring"))]
fn keyring_delete(id: &str) {
    if let Some(e) = entry(id) {
        let _ = e.delete_credential();
    }
}

// ---- no keyring ----

#[cfg(not(all(
    any(target_os = "linux", windows, target_os = "macos"),
    feature = "keyring"
)))]
fn keyring_probe() -> bool {
    false
}
#[cfg(not(all(
    any(target_os = "linux", windows, target_os = "macos"),
    feature = "keyring"
)))]
fn keyring_store(_: &str, _: &str) -> Result<(), String> {
    Err("no keyring".into())
}
#[cfg(not(all(
    any(target_os = "linux", windows, target_os = "macos"),
    feature = "keyring"
)))]
fn keyring_load(_: &str) -> Option<String> {
    None
}
#[cfg(not(all(
    any(target_os = "linux", windows, target_os = "macos"),
    feature = "keyring"
)))]
fn keyring_delete(_: &str) {}
