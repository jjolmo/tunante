//! Network folders over JNI: sources, test, secrets, cache settings, pins.
//!
//! The logic is `tunante_helper::netops`, shared with the desktop. Android
//! keeps no secret on disk from Rust: a source is always saved with
//! `remember = false` (memory only), and Kotlin stores the secret in the
//! Keystore and hands it back with `nativeNetSetSecret` at every start.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use jni::objects::{JClass, JString};
use jni::sys::{jboolean, jint};
use jni::JNIEnv;
use serde_json::{json, Value};
use tunante_core::db::Database;
use tunante_helper::netops::{self, NetOps, SourceForm, StateKind, TestResult};
use tunante_net::cache::FileStatus;

use crate::{fail, jstring_to_string, DB};

/// The source controller, made once the cache exists (`nativeOpenDb`).
pub(crate) static OPS: Mutex<Option<NetOps>> = Mutex::new(None);

/// "Con datos móviles: nada" on a metered network: no download at all, so a
/// track that is not on the phone is skipped. Read by the player's gate.
pub(crate) static NO_DOWNLOADS: AtomicBool = AtomicBool::new(false);

fn probe_opts(_db: &Database) -> tunante_helper::ProbeOpts {
    tunante_helper::ProbeOpts { fast: true, ..Default::default() }
}

pub(crate) fn start_ops(cache: &tunante_net::cache::NetCache, dbfile: &std::path::Path) {
    let mut ops = OPS.lock().unwrap();
    if ops.is_none() {
        *ops = Some(NetOps::new(cache.clone(), dbfile, probe_opts));
    }
}

pub(crate) fn ops() -> Option<NetOps> {
    OPS.lock().unwrap().clone()
}

/// Refresh every source (the Rescan button).
pub(crate) fn refresh_all() -> usize {
    let Some(ops) = ops() else { return 0 };
    let ids = ops.cache().source_ids();
    for id in &ids {
        ops.refresh(id);
    }
    ids.len()
}

fn kind_word(k: StateKind) -> &'static str {
    match k {
        StateKind::Online => "online",
        StateKind::Busy => "busy",
        StateKind::Offline => "offline",
        StateKind::Error => "error",
    }
}

/// The state chip of one source, for the library tree.
pub(crate) fn source_state(id: &str) -> (String, &'static str) {
    let Some(ops) = ops() else { return (String::new(), "offline") };
    let (text, kind) = netops::state_words(&ops.cache().state(id));
    (text, kind_word(kind))
}

pub(crate) fn folder_pinned(dir: &str) -> bool {
    ops().map(|o| o.is_folder_pinned(dir)).unwrap_or(false)
}

fn form_from(raw: &str) -> Result<SourceForm, String> {
    let v: Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let b = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(false);
    Ok(SourceForm {
        kind: s("kind"),
        name: s("name"),
        url: s("url"),
        folder: s("folder"),
        source_id: s("sourceId"),
        username: s("username"),
        password: s("password"),
        // Never durable from Rust on Android: Kotlin keeps it.
        remember: false,
        auth: s("auth"),
        key_path: s("keyPath"),
        passphrase: s("passphrase"),
        host_key: s("hostKey"),
        tls_pin: s("tlsPin"),
        allow_plain_http: b("allowPlainHttp"),
    })
}

fn test_json(r: &TestResult) -> Value {
    json!({
        "ok": r.ok, "message": r.message,
        "hostKey": r.host_key_fingerprint, "tlsFingerprint": r.tls_fingerprint,
        "needsTrust": r.needs_trust, "changed": r.changed,
    })
}

fn reply(env: &JNIEnv, out: String) -> jni::sys::jstring {
    env.new_string(out).expect("new_string").into_raw()
}

macro_rules! with_ops_db {
    ($name:literal, |$ops:ident, $db:ident| $body:expr) => {{
        let $ops = ops().ok_or(concat!($name, ": network folders unavailable"))?;
        let guard = DB.lock().unwrap();
        let $db = guard.as_ref().ok_or(concat!($name, " before nativeOpenDb"))?;
        $body
    }};
}

/// Every source with its state: `{ok, sources:[…]}`.
#[no_mangle]
pub extern "system" fn Java_com_tunante_android_NativeBridge_nativeNetSources(
    env: JNIEnv,
    _class: JClass,
) -> jni::sys::jstring {
    let out = (|| -> Result<String, String> {
        with_ops_db!("nativeNetSources", |ops, db| {
            let list: Vec<Value> = ops
                .list_sources(db)
                .into_iter()
                .map(|s| {
                    json!({
                        "id": s.id, "name": s.name, "kind": s.kind, "url": s.url,
                        "state": s.state_text, "stateKind": kind_word(s.state_kind),
                        "tracks": s.track_count, "mirrorRoot": s.mirror_root,
                        "refreshing": s.refreshing, "held": s.held_text,
                        "noIndex": s.no_index, "indexText": s.index_text,
                        "canBuildIndex": s.can_build_index, "buildingIndex": s.building_index,
                    })
                })
                .collect();
            Ok(json!({ "ok": true, "sources": list }).to_string())
        })
    })()
    .unwrap_or_else(fail);
    reply(&env, out)
}

/// Connect, ping and list the root. Blocking: call it from a thread.
#[no_mangle]
pub extern "system" fn Java_com_tunante_android_NativeBridge_nativeNetTest(
    mut env: JNIEnv,
    _class: JClass,
    form: JString,
) -> jni::sys::jstring {
    let out = (|| -> Result<String, String> {
        let form = form_from(&jstring_to_string(&mut env, &form)?)?;
        Ok(test_json(&netops::test_connection(&form)).to_string())
    })()
    .unwrap_or_else(fail);
    reply(&env, out)
}

/// The child folders of `dir` on the form's server:
/// `{ok:true, dir, folders:[…]}`, or a failed test's shape with `ok:false`.
/// Blocking: call it from a thread.
#[no_mangle]
pub extern "system" fn Java_com_tunante_android_NativeBridge_nativeNetBrowse(
    mut env: JNIEnv,
    _class: JClass,
    form: JString,
    dir: JString,
) -> jni::sys::jstring {
    let out = (|| -> Result<String, String> {
        let form = form_from(&jstring_to_string(&mut env, &form)?)?;
        let dir = tunante_net::source::normalize_folder(&jstring_to_string(&mut env, &dir)?);
        Ok(match netops::browse_full(&form, &dir) {
            Ok(folders) => json!({ "ok": true, "dir": dir, "folders": folders }).to_string(),
            Err(r) => test_json(&r).to_string(),
        })
    })()
    .unwrap_or_else(fail);
    reply(&env, out)
}

/// The browser closed: drop its connection.
#[no_mangle]
pub extern "system" fn Java_com_tunante_android_NativeBridge_nativeNetBrowseClose(_env: JNIEnv, _class: JClass) {
    netops::close_browser();
}

/// Add a source and start indexing it: `{ok, id}`. The secret stays in
/// memory; Kotlin stores it if the user asked to remember it.
#[no_mangle]
pub extern "system" fn Java_com_tunante_android_NativeBridge_nativeNetAdd(
    mut env: JNIEnv,
    _class: JClass,
    form: JString,
) -> jni::sys::jstring {
    let out = (|| -> Result<String, String> {
        let form = form_from(&jstring_to_string(&mut env, &form)?)?;
        with_ops_db!("nativeNetAdd", |ops, db| {
            let saved = ops.add_source(db, &form)?;
            Ok(json!({ "ok": true, "id": saved.id }).to_string())
        })
    })()
    .unwrap_or_else(fail);
    reply(&env, out)
}

/// Edit a source. An empty password keeps the one it has.
#[no_mangle]
pub extern "system" fn Java_com_tunante_android_NativeBridge_nativeNetUpdate(
    mut env: JNIEnv,
    _class: JClass,
    id: JString,
    form: JString,
) -> jni::sys::jstring {
    let out = (|| -> Result<String, String> {
        let id = jstring_to_string(&mut env, &id)?;
        let form = form_from(&jstring_to_string(&mut env, &form)?)?;
        with_ops_db!("nativeNetUpdate", |ops, db| {
            let saved = ops.update_source(db, &id, &form)?;
            Ok(json!({ "ok": true, "id": saved.id }).to_string())
        })
    })()
    .unwrap_or_else(fail);
    reply(&env, out)
}

/// The edit form of a source (secrets empty).
#[no_mangle]
pub extern "system" fn Java_com_tunante_android_NativeBridge_nativeNetSourceForm(
    mut env: JNIEnv,
    _class: JClass,
    id: JString,
) -> jni::sys::jstring {
    let out = (|| -> Result<String, String> {
        let id = jstring_to_string(&mut env, &id)?;
        with_ops_db!("nativeNetSourceForm", |ops, db| {
            let f = ops.source_form(db, &id).ok_or("no such source")?;
            let sftp = tunante_net::source::parse_sftp_url(&f.url);
            Ok(json!({
                "ok": true, "kind": f.kind, "name": f.name, "url": f.url, "folder": f.folder,
                "host": sftp.as_ref().map(|u| u.host.clone()).unwrap_or_default(),
                "port": sftp.as_ref().map(|u| u.port).unwrap_or(22),
                "username": f.username, "auth": f.auth, "keyPath": f.key_path, "hostKey": f.host_key,
                "tlsPin": f.tls_pin, "allowPlainHttp": f.allow_plain_http,
            })
            .to_string())
        })
    })()
    .unwrap_or_else(fail);
    reply(&env, out)
}

/// Remove a source with its tracks and its mirror.
#[no_mangle]
pub extern "system" fn Java_com_tunante_android_NativeBridge_nativeNetRemove(
    mut env: JNIEnv,
    _class: JClass,
    id: JString,
) -> jni::sys::jstring {
    let out = (|| -> Result<String, String> {
        let id = jstring_to_string(&mut env, &id)?;
        with_ops_db!("nativeNetRemove", |ops, db| {
            ops.remove_source(db, &id)?;
            Ok(json!({ "ok": true }).to_string())
        })
    })()
    .unwrap_or_else(fail);
    reply(&env, out)
}

/// Re-index a source now (retrying it if it was offline or failed).
#[no_mangle]
pub extern "system" fn Java_com_tunante_android_NativeBridge_nativeNetRefresh(
    mut env: JNIEnv,
    _class: JClass,
    id: JString,
) {
    if let (Ok(id), Some(ops)) = (jstring_to_string(&mut env, &id), ops()) {
        ops.retry(&id);
    }
}

/// "Crear índice en el servidor" (SFTP): `{ok}` or `{ok:false, error}`.
/// The answer arrives as an `indexBuilt` event of `nativeNetTick`.
#[no_mangle]
pub extern "system" fn Java_com_tunante_android_NativeBridge_nativeNetBuildIndex(
    mut env: JNIEnv,
    _class: JClass,
    id: JString,
) -> jni::sys::jstring {
    let out = (|| -> Result<String, String> {
        let id = jstring_to_string(&mut env, &id)?;
        with_ops_db!("nativeNetBuildIndex", |ops, db| {
            ops.build_server_index(db, &id)?;
            Ok(json!({ "ok": true }).to_string())
        })
    })()
    .unwrap_or_else(fail);
    reply(&env, out)
}

/// Hand a stored secret over for this process. Call before
/// `nativeRestoreSession`; it needs no database.
#[no_mangle]
pub extern "system" fn Java_com_tunante_android_NativeBridge_nativeNetSetSecret(
    mut env: JNIEnv,
    _class: JClass,
    id: JString,
    secret: JString,
) {
    match (jstring_to_string(&mut env, &id), jstring_to_string(&mut env, &secret)) {
        (Ok(id), Ok(secret)) => tunante_net::secrets::set_in_memory(&id, &secret),
        _ => log::error!("nativeNetSetSecret: bad arguments"),
    }
}

/// `metered`: no prefetch or offline batches. `noDownloads`: nothing at all
/// downloads ("Con datos móviles: nada" while on mobile data).
#[no_mangle]
pub extern "system" fn Java_com_tunante_android_NativeBridge_nativeSetMetered(
    _env: JNIEnv,
    _class: JClass,
    metered: jboolean,
    no_downloads: jboolean,
) {
    NO_DOWNLOADS.store(no_downloads != 0, Ordering::Relaxed);
    if let Some(ops) = ops() {
        ops.cache().set_metered(metered != 0);
        // "nada" also pauses indexing downloads; nativeNetTick stops refreshes.
        ops.cache().set_background_allowed(no_downloads == 0);
    }
}

/// `{ok, cached, pinned, cap}` in bytes.
#[no_mangle]
pub extern "system" fn Java_com_tunante_android_NativeBridge_nativeNetUsage(
    env: JNIEnv,
    _class: JClass,
) -> jni::sys::jstring {
    let out = match ops() {
        Some(ops) => {
            let (cached, pinned, cap) = ops.usage();
            json!({ "ok": true, "cached": cached, "pinned": pinned, "cap": cap }).to_string()
        }
        None => fail("network folders unavailable"),
    };
    reply(&env, out)
}

/// Empty the cache, keeping what is saved offline.
#[no_mangle]
pub extern "system" fn Java_com_tunante_android_NativeBridge_nativeNetClearCache(
    _env: JNIEnv,
    _class: JClass,
) {
    if let Some(ops) = ops() {
        ops.clear_cache();
    }
}

#[no_mangle]
pub extern "system" fn Java_com_tunante_android_NativeBridge_nativeNetSetCap(
    _env: JNIEnv,
    _class: JClass,
    mb: jint,
) {
    if let Some(ops) = ops() {
        ops.cache().set_cap_bytes(mb.max(0) as u64 * 1024 * 1024);
    }
}

/// "Guardar sin conexión" on a mirror folder, or its undo.
#[no_mangle]
pub extern "system" fn Java_com_tunante_android_NativeBridge_nativeNetPinFolder(
    mut env: JNIEnv,
    _class: JClass,
    path: JString,
    on: jboolean,
) {
    let (Ok(path), Some(ops)) = (jstring_to_string(&mut env, &path), ops()) else { return };
    if on != 0 {
        ops.pin_folder(&path);
    } else {
        ops.unpin_folder(&path);
    }
}

#[no_mangle]
pub extern "system" fn Java_com_tunante_android_NativeBridge_nativeNetFolderPinned(
    mut env: JNIEnv,
    _class: JClass,
    path: JString,
) -> jboolean {
    match jstring_to_string(&mut env, &path) {
        Ok(p) => folder_pinned(&p) as jboolean,
        Err(_) => 0,
    }
}

fn status_word(s: FileStatus) -> &'static str {
    match s {
        FileStatus::Local => "local",
        FileStatus::Remote => "remote",
        FileStatus::Queued => "queued",
        FileStatus::Downloading(_) => "downloading",
        FileStatus::Cached => "cached",
        FileStatus::Pinned => "pinned",
        FileStatus::Unavailable => "unavailable",
    }
}

/// `{ok, status:{dir: word}}` for a JSON array of mirror folders, from the
/// tracks under each: pinned (all kept offline), cached (all on the phone),
/// downloading, partial (some), unavailable (none, source unreachable), or "".
#[no_mangle]
pub extern "system" fn Java_com_tunante_android_NativeBridge_nativeNetFolderStatus(
    mut env: JNIEnv,
    _class: JClass,
    dirs: JString,
) -> jni::sys::jstring {
    let out = (|| -> Result<String, String> {
        let dirs: Vec<String> =
            serde_json::from_str(&jstring_to_string(&mut env, &dirs)?).map_err(|e| e.to_string())?;
        let ops = ops().ok_or("network folders unavailable")?;
        let guard = DB.lock().unwrap();
        let db = guard.as_ref().ok_or("nativeNetFolderStatus before nativeOpenDb")?;
        let mut map = serde_json::Map::new();
        for d in dirs {
            let tracks = db.get_tracks_by_folder(&d).unwrap_or_default();
            let (mut total, mut on_phone, mut pinned, mut busy, mut gone) = (0, 0, 0, false, 0);
            for t in &tracks {
                total += 1;
                match ops.cache().file_status(&t.path) {
                    FileStatus::Pinned => {
                        on_phone += 1;
                        pinned += 1;
                    }
                    FileStatus::Cached | FileStatus::Local => on_phone += 1,
                    FileStatus::Downloading(_) | FileStatus::Queued => busy = true,
                    FileStatus::Unavailable => gone += 1,
                    FileStatus::Remote => {}
                }
            }
            let word = if total == 0 {
                ""
            } else if busy {
                "downloading"
            } else if pinned == total {
                "pinned"
            } else if on_phone == total {
                "cached"
            } else if on_phone > 0 {
                "partial"
            } else if gone > 0 {
                "unavailable"
            } else {
                ""
            };
            map.insert(d, Value::from(word));
        }
        Ok(json!({ "ok": true, "status": map }).to_string())
    })()
    .unwrap_or_else(fail);
    reply(&env, out)
}

/// The source a mirror path belongs to, for the offline banner:
/// `{ok, id, name, state, stateKind, retryIn}` (retryIn -1: unknown), or
/// `{ok, id:""}` for a local path.
#[no_mangle]
pub extern "system" fn Java_com_tunante_android_NativeBridge_nativeNetSourceOf(
    mut env: JNIEnv,
    _class: JClass,
    path: JString,
) -> jni::sys::jstring {
    let out = (|| -> Result<String, String> {
        let path = jstring_to_string(&mut env, &path)?;
        let Some(ops) = ops() else { return Ok(json!({ "ok": true, "id": "" }).to_string()) };
        let Some(id) = ops.cache().source_of(&path) else {
            return Ok(json!({ "ok": true, "id": "" }).to_string());
        };
        let name = ops.cache().db().net_source(&id).ok().flatten().map(|r| r.name).unwrap_or_default();
        let (state, kind) = netops::state_words(&ops.cache().state(&id));
        let retry = ops.cache().retry_in(&id).map(|s| s as i64).unwrap_or(-1);
        Ok(json!({ "ok": true, "id": id, "name": name, "state": state,
                   "stateKind": kind_word(kind), "retryIn": retry })
        .to_string())
    })()
    .unwrap_or_else(fail);
    reply(&env, out)
}

/// How many upcoming tracks are prefetched (0–10).
#[no_mangle]
pub extern "system" fn Java_com_tunante_android_NativeBridge_nativeNetSetPrefetch(
    _env: JNIEnv,
    _class: JClass,
    n: jint,
) {
    if let Some(p) = crate::ENGINE.lock().unwrap().as_mut() {
        p.set_prefetch(n.clamp(0, 10) as usize);
    }
}

/// `{ok, status:{path: word}}` for a JSON array of track paths. Words:
/// local, remote, queued, downloading, cached, pinned, unavailable.
#[no_mangle]
pub extern "system" fn Java_com_tunante_android_NativeBridge_nativeNetFileStatus(
    mut env: JNIEnv,
    _class: JClass,
    paths: JString,
) -> jni::sys::jstring {
    let out = (|| -> Result<String, String> {
        let paths: Vec<String> =
            serde_json::from_str(&jstring_to_string(&mut env, &paths)?).map_err(|e| e.to_string())?;
        let ops = ops().ok_or("network folders unavailable")?;
        let mut map = serde_json::Map::new();
        for p in paths {
            map.insert(p.clone(), Value::from(status_word(ops.cache().file_status(&p))));
        }
        Ok(json!({ "ok": true, "status": map }).to_string())
    })()
    .unwrap_or_else(fail);
    reply(&env, out)
}

/// The periodic part, from the UI's 500 ms poll: reconnect backoff, refresh
/// at start and every `refresh_min` minutes (0: only at start), and what
/// finished since the last call. `{ok, dirty, events:[…]}`.
#[no_mangle]
pub extern "system" fn Java_com_tunante_android_NativeBridge_nativeNetTick(
    env: JNIEnv,
    _class: JClass,
    refresh_min: jint,
) -> jni::sys::jstring {
    let out = match ops() {
        Some(ops) => {
            if NO_DOWNLOADS.load(Ordering::Relaxed) {
                // On mobile data with "nada": reconnect backoff only, no indexing.
                ops.cache().tick();
                ops.probe_played();
            } else {
                let interval = (refresh_min > 0).then(|| Duration::from_secs(refresh_min as u64 * 60));
                ops.tick(interval);
            }
            let events: Vec<Value> = ops
                .drain()
                .into_iter()
                .map(|e| match e {
                    netops::OpsEvent::Indexed { id, ok, message } => {
                        json!({ "type": "indexed", "id": id, "ok": ok, "message": message })
                    }
                    netops::OpsEvent::Test(r) => {
                        let mut v = test_json(&r);
                        v["type"] = Value::from("test");
                        v
                    }
                    netops::OpsEvent::Browse(r) => json!({ "type": "browse", "dir": r.dir }),
                    netops::OpsEvent::Removed { id, error } => {
                        json!({ "type": "removed", "id": id, "error": error })
                    }
                    netops::OpsEvent::HeldRemoved { id, result } => {
                        json!({ "type": "held", "id": id, "ok": result.is_ok(), "error": result.err() })
                    }
                    netops::OpsEvent::CacheCleared { freed } => json!({ "type": "cleared", "freed": freed }),
                    netops::OpsEvent::LibraryChanged => json!({ "type": "library" }),
                    netops::OpsEvent::IndexBuilt { id, ok, message } => {
                        json!({ "type": "indexBuilt", "id": id, "ok": ok, "message": message })
                    }
                })
                .collect();
            let dirty = ops.cache().take_dirty() || !events.is_empty();
            json!({ "ok": true, "dirty": dirty, "events": events }).to_string()
        }
        None => json!({ "ok": true, "dirty": false, "events": [] }).to_string(),
    };
    reply(&env, out)
}
