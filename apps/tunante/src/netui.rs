//! Network sources for this app's screens: a thin layer over
//! `tunante_helper::netops` that adds the desktop's settings keys and the
//! draining from the 500 ms timer. Without the `net` feature every call is a
//! no-op with the same signature.

// API for the network-folder screens; parts stay unused until they are wired.
#![allow(dead_code, unused_imports)]

use std::path::Path;

use tunante_core::db::Database;
pub use tunante_helper::netops::{HeldView, OpsEvent, SourceForm, SourceSaved, SourceView, StateKind, TestResult};

use crate::netlink::NetCache;

/// What the timer should do after [`NetUi::tick`].
#[derive(Debug, Default)]
pub struct NetTick {
    /// Re-read the library (a refresh finished, or stubs are arriving).
    pub library_changed: bool,
    /// Source states, cache usage or file states changed: redraw source rows,
    /// the "Red" column and the usage bar.
    pub sources_changed: bool,
    /// A folder cover was downloaded: forget remembered art misses.
    pub art_changed: bool,
    /// Refreshes that ended: (source id, ok, Spanish message).
    pub indexed: Vec<(String, bool, String)>,
    /// The last "Probar conexión" answer, if one arrived.
    pub test: Option<TestResult>,
}

/// Whether a library path is a network track or folder (no file manager, no
/// tag editing, ratings in the database only).
pub fn is_remote(path: &str) -> bool {
    tunante_core::netroot::is_in_mirror_str(tunante_core::vgm_path::parse_vgm_path(path).0)
}

/// The name to show for a folder inside the mirror: the source's name for its
/// root, the remote name for a renamed folder. `None` for anything else.
pub fn folder_name(db: &Database, path: &str) -> Option<String> {
    if !tunante_core::netroot::is_in_mirror_str(path) {
        return None;
    }
    let path = path.trim_end_matches(['/', '\\']);
    if let Some(s) = db
        .net_sources()
        .ok()?
        .into_iter()
        .find(|s| Path::new(&s.mirror_root) == Path::new(path))
    {
        return Some(s.name);
    }
    db.net_renamed_dirs()
        .ok()?
        .into_iter()
        .find(|(dir, _)| Path::new(dir) == Path::new(path))
        .map(|(_, name)| name)
}

pub fn set_cap_mb(db: &Database, net: Option<&NetCache>, mb: u64) {
    let _ = db.set_setting("net.cache_cap_mb", &mb.to_string());
    #[cfg(feature = "net")]
    if let Some(n) = net {
        n.set_cap_bytes(mb * 1024 * 1024);
    }
    #[cfg(not(feature = "net"))]
    let _ = net;
}

/// The caller also hands the new value to `Player::set_prefetch`.
pub fn set_prefetch(db: &Database, n: usize) {
    let _ = db.set_setting("net.prefetch", &n.to_string());
}

/// Minutes between automatic refreshes; 0 turns them off.
pub fn set_refresh_min(db: &Database, minutes: u64) {
    let _ = db.set_setting("net.refresh_min", &minutes.to_string());
}

#[cfg(feature = "net")]
pub use real::NetUi;
#[cfg(not(feature = "net"))]
pub use stub::NetUi;

#[cfg(feature = "net")]
mod real {
    use std::cell::Cell;
    use std::path::Path;
    use std::time::Duration;

    use tunante_core::db::Database;
    use tunante_helper::netops::{self, NetOps};

    use super::*;

    /// Ticks (500 ms) before the first automatic refresh: the window's first
    /// seconds belong to the window, as with the startup scan.
    const STARTUP_TICKS: u64 = 10;
    /// While a refresh runs, re-read the library this often so stubs appear.
    const LIBRARY_EVERY: u64 = 10;

    pub struct NetUi {
        ops: Option<NetOps>,
        ticks: Cell<u64>,
    }

    impl NetUi {
        pub fn new(net: Option<&NetCache>, dbfile: &Path) -> NetUi {
            NetUi {
                ops: net.map(|n| NetOps::new(n.clone(), dbfile, crate::probe_opts)),
                ticks: Cell::new(0),
            }
        }

        /// Whether network folders work in this run (the cache started).
        pub fn available(&self) -> bool {
            self.ops.is_some()
        }

        /// For the note next to the password field.
        pub fn secrets_go_to_file(&self) -> bool {
            netops::secrets_go_to_file()
        }

        fn ops(&self) -> Result<&NetOps, String> {
            self.ops
                .as_ref()
                .ok_or_else(|| tunante_core::i18n::tr("Las carpetas de red no están disponibles"))
        }

        pub fn add_source(&self, db: &Database, form: &SourceForm) -> Result<SourceSaved, String> {
            self.ops()?.add_source(db, form)
        }

        pub fn update_source(&self, db: &Database, id: &str, form: &SourceForm) -> Result<SourceSaved, String> {
            self.ops()?.update_source(db, id, form)
        }

        pub fn remove_source(&self, db: &Database, id: &str) -> Result<(), String> {
            self.ops()?.remove_source(db, id)
        }

        pub fn source_form(&self, db: &Database, id: &str) -> Option<SourceForm> {
            self.ops.as_ref()?.source_form(db, id)
        }

        pub fn list_sources(&self, db: &Database) -> Vec<SourceView> {
            self.ops.as_ref().map(|o| o.list_sources(db)).unwrap_or_default()
        }

        /// The answer arrives in [`NetTick::test`].
        pub fn start_test(&self, form: SourceForm) {
            if let Some(o) = &self.ops {
                o.start_test(form);
            }
        }

        pub fn refresh_source(&self, id: &str) {
            if let Some(o) = &self.ops {
                o.refresh(id);
            }
        }

        pub fn cancel_refresh(&self, id: &str) {
            if let Some(o) = &self.ops {
                o.cancel_refresh(id);
            }
        }

        /// "Reintentar": reconnect now, then refresh.
        pub fn retry(&self, id: &str) {
            if let Some(o) = &self.ops {
                o.retry(id);
            }
        }

        pub fn held_dirs(&self, id: &str) -> Vec<HeldView> {
            self.ops.as_ref().map(|o| o.held_dirs(id)).unwrap_or_default()
        }

        pub fn confirm_remove_held(&self, db: &Database, id: &str) -> Result<usize, String> {
            self.ops()?.confirm_remove_held(db, id)
        }

        pub fn pin_track(&self, path: &str) {
            if let Some(o) = &self.ops {
                o.pin_track(path);
            }
        }

        pub fn unpin_track(&self, path: &str) {
            if let Some(o) = &self.ops {
                o.unpin_track(path);
            }
        }

        pub fn is_track_pinned(&self, path: &str) -> bool {
            self.ops.as_ref().is_some_and(|o| o.is_track_pinned(path))
        }

        /// `dir` is a mirror folder path, or a source's mirror root.
        pub fn pin_folder(&self, dir: &str) {
            if let Some(o) = &self.ops {
                o.pin_folder(dir);
            }
        }

        pub fn unpin_folder(&self, dir: &str) {
            if let Some(o) = &self.ops {
                o.unpin_folder(dir);
            }
        }

        pub fn is_folder_pinned(&self, dir: &str) -> bool {
            self.ops.as_ref().is_some_and(|o| o.is_folder_pinned(dir))
        }

        pub fn fetch_folder(&self, dir: &str) {
            if let Some(o) = &self.ops {
                o.fetch_folder(dir);
            }
        }

        /// "Vaciar caché": everything but pins and what is in use.
        pub fn clear_cache(&self) {
            if let Some(o) = &self.ops {
                o.clear_cache();
            }
        }

        pub fn clear_source_cache(&self, id: &str) {
            if let Some(o) = &self.ops {
                o.clear_source_cache(id);
            }
        }

        /// (cached bytes, of which pinned, cap bytes; 0 = no cap).
        pub fn usage(&self) -> (u64, u64, u64) {
            self.ops.as_ref().map(|o| o.usage()).unwrap_or((0, 0, 0))
        }

        /// From the 500 ms timer.
        pub fn tick(&self, db: &Database) -> NetTick {
            let mut out = NetTick::default();
            let Some(o) = &self.ops else { return out };
            let t = self.ticks.get() + 1;
            self.ticks.set(t);
            if t >= STARTUP_TICKS {
                let minutes = crate::netsetup::refresh_minutes(db);
                o.tick((minutes > 0).then(|| Duration::from_secs(minutes * 60)));
            }
            for ev in o.drain() {
                match ev {
                    OpsEvent::Indexed { id, ok, message } => {
                        out.library_changed = true;
                        out.sources_changed = true;
                        out.indexed.push((id, ok, message));
                    }
                    OpsEvent::Test(r) => out.test = Some(r),
                }
            }
            if o.any_refreshing() && t % LIBRARY_EVERY == 0 {
                out.library_changed = true;
            }
            out.sources_changed |= o.cache().take_dirty();
            out.art_changed = o.cache().take_art_dirty();
            out
        }
    }
}

#[cfg(not(feature = "net"))]
mod stub {
    use std::path::Path;

    use tunante_core::db::Database;

    use super::*;

    pub struct NetUi;

    fn unavailable() -> String {
        tunante_core::i18n::tr("Las carpetas de red no están disponibles")
    }

    impl NetUi {
        pub fn new(_: Option<&NetCache>, _: &Path) -> NetUi {
            NetUi
        }
        pub fn available(&self) -> bool {
            false
        }
        pub fn secrets_go_to_file(&self) -> bool {
            false
        }
        pub fn add_source(&self, _: &Database, _: &SourceForm) -> Result<SourceSaved, String> {
            Err(unavailable())
        }
        pub fn update_source(&self, _: &Database, _: &str, _: &SourceForm) -> Result<SourceSaved, String> {
            Err(unavailable())
        }
        pub fn remove_source(&self, _: &Database, _: &str) -> Result<(), String> {
            Err(unavailable())
        }
        pub fn source_form(&self, _: &Database, _: &str) -> Option<SourceForm> {
            None
        }
        pub fn list_sources(&self, _: &Database) -> Vec<SourceView> {
            Vec::new()
        }
        pub fn start_test(&self, _: SourceForm) {}
        pub fn refresh_source(&self, _: &str) {}
        pub fn cancel_refresh(&self, _: &str) {}
        pub fn retry(&self, _: &str) {}
        pub fn held_dirs(&self, _: &str) -> Vec<HeldView> {
            Vec::new()
        }
        pub fn confirm_remove_held(&self, _: &Database, _: &str) -> Result<usize, String> {
            Err(unavailable())
        }
        pub fn pin_track(&self, _: &str) {}
        pub fn unpin_track(&self, _: &str) {}
        pub fn is_track_pinned(&self, _: &str) -> bool {
            false
        }
        pub fn pin_folder(&self, _: &str) {}
        pub fn unpin_folder(&self, _: &str) {}
        pub fn is_folder_pinned(&self, _: &str) -> bool {
            false
        }
        pub fn fetch_folder(&self, _: &str) {}
        pub fn clear_cache(&self) {}
        pub fn clear_source_cache(&self, _: &str) {}
        pub fn usage(&self) -> (u64, u64, u64) {
            (0, 0, 0)
        }
        pub fn tick(&self, _: &Database) -> NetTick {
            NetTick::default()
        }
    }
}
