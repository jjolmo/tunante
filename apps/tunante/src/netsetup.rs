//! Starting the network cache and reading its settings.

use std::path::Path;

use tunante_core::db::Database;

use crate::netlink::NetCache;

/// Default cache cap: 5 GB for the default desktop build, 2 GB for the phone
/// build (no tray). The shell is chosen by width at run time, so the build
/// decides.
pub const DEFAULT_CAP_MB: u64 = if cfg!(feature = "tray") { 5 * 1024 } else { 2 * 1024 };

pub fn cap_setting(db: &Database) -> u64 {
    db.get_setting("net.cache_cap_mb")
        .ok()
        .flatten()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_CAP_MB)
}

pub fn prefetch_setting(db: &Database) -> usize {
    db.get_setting("net.prefetch").ok().flatten().and_then(|v| v.parse().ok()).unwrap_or(3)
}

pub fn background_setting(db: &Database) -> bool {
    db.get_setting("net.background").ok().flatten().map(|v| v != "0").unwrap_or(true)
}

pub fn refresh_minutes(db: &Database) -> u64 {
    db.get_setting("net.refresh_min").ok().flatten().and_then(|v| v.parse().ok()).unwrap_or(60)
}

/// The mirror lives next to the database: its paths are database keys.
#[cfg(feature = "net")]
pub fn start(dbfile: &Path, db: &Database) -> Option<NetCache> {
    let dir = dbfile.parent()?.to_path_buf();
    let root = dir.join("net");
    tunante_core::netroot::set_net_root(root.clone());
    tunante_net::secrets::set_dir(dir);
    match NetCache::start(dbfile, root) {
        Ok(c) => {
            c.set_cap_bytes(cap_setting(db) * 1024 * 1024);
            c.set_background_allowed(background_setting(db));
            watch_metered(c.clone());
            Some(c)
        }
        Err(e) => {
            log::warn!("network folders unavailable: {e}");
            None
        }
    }
}

#[cfg(not(feature = "net"))]
pub fn start(dbfile: &Path, _db: &Database) -> Option<NetCache> {
    let _ = dbfile;
    None
}

/// Follow NetworkManager's `Metered` property (1 = yes, 3 = guessed yes) so a
/// phone on mobile data downloads only what is pressed. Without
/// NetworkManager the network is taken as unmetered.
#[cfg(all(feature = "net", target_os = "linux"))]
pub fn watch_metered(cache: NetCache) {
    std::thread::Builder::new()
        .name("net-metered".into())
        .spawn(move || {
            let mut last: Option<bool> = None;
            loop {
                let metered = metered_now().unwrap_or(false);
                if last != Some(metered) {
                    cache.set_metered(metered);
                    last = Some(metered);
                }
                std::thread::sleep(std::time::Duration::from_secs(30));
            }
        })
        .ok();
}

#[cfg(all(feature = "net", target_os = "linux"))]
fn metered_now() -> Option<bool> {
    let conn = zbus::blocking::Connection::system().ok()?;
    let reply = conn
        .call_method(
            Some("org.freedesktop.NetworkManager"),
            "/org/freedesktop/NetworkManager",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.freedesktop.NetworkManager", "Metered"),
        )
        .ok()?;
    let v: zbus::zvariant::OwnedValue = reply.body().deserialize().ok()?;
    let m: u32 = u32::try_from(v).ok()?;
    Some(m == 1 || m == 3)
}

#[cfg(not(all(feature = "net", target_os = "linux")))]
pub fn watch_metered(_cache: NetCache) {}
