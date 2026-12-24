//! tunante — Tunante for the phone.
//!
//! Native Slint, no webview. The emulator cores are not linked into this program
//! at all: they live in the `tunante-decoder` helper, spawned per track and per
//! scanned file, so the tens of megabytes a console core allocates never land
//! here. Measured, one process per backend: an NDS core costs ~43 MB while it
//! plays and nothing a moment later.
//!
//! Three tabs, and a switcher that sits along the bottom edge in portrait and
//! moves to a side rail when the phone is turned.
//!
//! # Running it
//!
//! ```text
//! tunante                     open the library it already knows
//! tunante <fichero>           play that file, queueing its folder
//! tunante --scan <carpeta>    scan a folder into the library first
//! ```
//!
//! # Instruments
//!
//! A few more flags exist, and they are not features — they are how the app gets
//! measured and driven from a shell when nobody can put a finger on the glass:
//!
//! ```text
//! tunante --rows N            fake rows, to measure what the list costs
//! tunante --focus-search      start on Library with the search focused
//! tunante --mode N            start on Library in view N (0..3)
//! tunante --open-playlist X   start inside the playlist named X
//! ```
//!
//! `--rows` fills the library tab with generated entries at a size no real
//! collection reaches; the real library never materialises every row. Read
//! **PSS** from `/proc/<pid>/smaps_rollup`, not RSS — RSS counts shared library
//! pages the session already has resident and overstates this several times.
//!
//! `--focus-search` exists because a compositor only raises the on-screen
//! keyboard when the last input came from touch, so focusing the field from a
//! shell proves the request is sent but not that the keyboard appears.
//!
//! `--mode` and `--open-playlist` reach a view that otherwise takes two taps.
//! A desktop session will happily move the pointer over this window and then
//! drop the button event on the floor, so "does this screen draw correctly?" is
//! not answerable by clicking from a script — only by starting there.

mod boost;
mod debuglog;
mod dnd;
mod theme_watch;
mod integrate;
mod buttons;
mod shortcuts;
// logind, reached over D-Bus, and only `mpris` uses it.
#[cfg(target_os = "linux")]
mod inhibit;
mod library;
mod mpris;
mod osd;
// The panel's Wayland half: a layer surface, because a Wayland client cannot
// place a window of its own. Linux-only, and only with the tray.
#[cfg(all(target_os = "linux", feature = "tray"))]
mod osd_layer;
mod output;
mod filedialog;
mod picker;
mod netlink;
mod netsetup;
mod netui;
mod netview;
mod player;
mod single;
mod store;
mod tray;
mod activation;
mod placement;
#[cfg(all(any(target_os = "macos", target_os = "windows"), feature = "tray"))]
mod tray_wheel;
mod update;
use tunante_core::session;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use slint::{Model, ModelRc, SharedString, VecModel};

use tunante_core::db::Database;

slint::include_modules!();

/// Where to re-launch this app from, taken once before anything can move it.
///
/// Asking `current_exe()` *after* an update is a trap, and it is the one the
/// restart button fell into: the Linux swap renames the running binary aside
/// and deletes it, so `/proc/self/exe` then reads "…/tunante.old (deleted)",
/// the spawn fails with ENOENT, and the app exited anyway — closed, never
/// reopened. Inside an AppImage it points into a squashfs that is unmounted
/// when this process dies, and on macOS into the bundle the swap replaced.
///
/// A *path* survives all three, because the path is exactly what the updater
/// writes the new version to. `$APPIMAGE` wins where it exists: that outer
/// file, not anything under the mount, is what the AppImage arm replaces.
static RELAUNCH_PATH: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();

fn capture_relaunch_path() {
    let _ = RELAUNCH_PATH.set(
        std::env::var_os("APPIMAGE")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::current_exe().ok()),
    );
}

/// Start a fresh copy of the app, or say why not.
///
/// Returns an error instead of exiting: a caller that cannot restart has to be
/// able to stay alive and report, rather than take the app down with it. The
/// single-instance socket is only dropped once the path is known good, so the
/// usual failure costs nothing.
fn relaunch() -> Result<(), String> {
    let exe = RELAUNCH_PATH
        .get()
        .cloned()
        .flatten()
        .ok_or_else(|| tunante_core::i18n::tr("no se sabe desde dónde relanzar la app"))?;
    if !exe.is_file() {
        return Err(tunante_core::i18n::tr("el ejecutable ya no está en {}")
            .replace("{}", &exe.display().to_string()));
    }
    // Drop the socket first so the child becomes primary instead of handing
    // straight back to a process on its way out.
    single::release();
    let mut cmd = std::process::Command::new(&exe);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| {
            tunante_core::i18n::tr("no se pudo relanzar: {}").replace("{}", &e.to_string())
        })
}

thread_local! {
    /// What a notch of the tray's wheel should do, registered once the player
    /// and the window exist.
    ///
    /// It lives here so the tray thread can ask for it the instant it happens:
    /// waiting for the 500 ms tick to notice made the volume feel like it was
    /// dragging its feet, and a wheel spun quickly arrived as two or three
    /// jumps instead of a slide.
    static TRAY_SCROLL: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };

    /// What the tray's clicks and menu ask for, registered the same way and
    /// for the same reason as [`TRAY_SCROLL`].
    static TRAY_ACTIONS: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
}

/// Carry out whatever the tray has queued. UI thread only — `tray.rs` posts it
/// through Slint's event loop, and the 500 ms tick calls it as a backstop.
pub fn run_tray_actions() {
    TRAY_ACTIONS.with(|w| {
        if let Ok(w) = w.try_borrow() {
            if let Some(work) = w.as_ref() {
                work();
            }
        }
    });
}

/// Fold the notches the tray has collected into the volume. UI thread only —
/// `tray.rs` posts it through Slint's event loop.
pub fn run_tray_scroll() {
    TRAY_SCROLL.with(|w| {
        if let Ok(w) = w.try_borrow() {
            if let Some(work) = w.as_ref() {
                work();
            }
        }
    });
}

/// `tunante --help`.
const USAGE: &str = "\
Usage: tunante [OPTIONS] [FILE]

  FILE                Play this file (handed to the running Tunante if there is one).
  --index <folder>    Build or update <folder>/.tunante-index, the index a network
                      folder imports instead of reading the files, and exit. Run it
                      on the machine that has the music on disk. Needs
                      tunante-decoder next to this binary (or TUNANTE_DECODER).
  --scan <folder>     Add <folder> to the library and scan it before the window opens.
  --update            Check for a new version, install it and exit.
  -h, --help          Show this help.
";

/// `tunante --index <folder>`: headless, before any window, tray, D-Bus or
/// network cache. Progress goes to stderr; the exit status says how it went.
fn run_index(folder: &std::path::Path) -> ! {
    let decoder = tunante_helper::decoder_path();
    let found = decoder.is_file()
        || std::env::var_os("PATH")
            .is_some_and(|paths| std::env::split_paths(&paths).any(|d| d.join(&decoder).is_file()));
    if !found {
        eprintln!(
            "tunante --index: {} not found; install it next to this binary or set TUNANTE_DECODER",
            decoder.display()
        );
        std::process::exit(3);
    }
    eprintln!("indexing {}…", folder.display());
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let mut last_shown = 0usize;
    let started = std::time::Instant::now();
    let result = tunante_helper::server_index::build_index(folder, &cancel, |p| {
        if p.scanned - last_shown >= 100 || p.scanned == p.total {
            last_shown = p.scanned;
            eprintln!("  {}/{}  tracks {}  failed {}  {}", p.scanned, p.total, p.added, p.failed, p.current);
        }
    });
    match result {
        Ok(s) => {
            eprintln!(
                "wrote {}: {} files, {} tracks ({} written by this run, {} removed) in {:.1} s",
                s.index_path.display(),
                s.files,
                s.tracks,
                s.added,
                s.removed,
                started.elapsed().as_secs_f64()
            );
            std::process::exit(0);
        }
        Err(e) => {
            eprintln!("tunante --index: {e}");
            std::process::exit(1);
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    debuglog::install();

    // Command-line modes that never open a window: before everything else.
    {
        let args: Vec<String> = std::env::args().collect();
        if args.iter().skip(1).any(|a| a == "--help" || a == "-h") {
            print!("{USAGE}");
            return Ok(());
        }
        if let Some(i) = args.iter().position(|a| a == "--index") {
            match args.get(i + 1) {
                Some(folder) => run_index(std::path::Path::new(folder)),
                None => {
                    eprintln!("tunante --index needs a folder\n\n{USAGE}");
                    std::process::exit(2);
                }
            }
        }
    }
    // Before anything else: the updater must not be able to move the answer.
    capture_relaunch_path();

    // The old desktop's crash courtesy: a panic writes crash.log next to the
    // database and says so out loud, instead of a window that just vanishes.
    {
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let msg = format!("{info}");
            let log = std::env::var_os("XDG_DATA_HOME")
                .map(std::path::PathBuf::from)
                .or_else(|| {
                    std::env::var_os("HOME")
                        .map(|h| std::path::PathBuf::from(h).join(".local/share"))
                })
                .unwrap_or_else(std::env::temp_dir)
                .join("tunante-crash.log");
            let _ = std::fs::write(&log, &msg);
            #[cfg(target_os = "linux")]
            {
                // Translated with whatever catalog is loaded; before init the
                // lookup returns the source, which is still a dialog.
                let text = tunante_core::i18n::tr("Tunante se ha caído.\n\n{}\n\nDetalles en {}")
                    .replacen("{}", &msg, 1)
                    .replacen("{}", &log.display().to_string(), 1);
                let _ = std::process::Command::new("zenity")
                    .args(["--error", "--no-markup", "--text", &text])
                    .spawn()
                    .or_else(|_| {
                        std::process::Command::new("kdialog")
                            .args(["--error", &text])
                            .spawn()
                    });
            }
            default_hook(info);
        }));
    }

    // Before anything else, and on this thread: `main` is where the Slint event
    // loop runs, and the clamp is per-thread. See boost.rs for the measurements
    // — this is the difference between 68 fps and 112 on the phone.
    if !boost::ask_for_ui_clock() {
        eprintln!("uclamp no disponible: la interfaz irá a la frecuencia que elija el gobernador");
    }

    let args: Vec<String> = std::env::args().collect();
    let arg_value = |name: &str| -> Option<String> {
        args.iter().skip_while(|a| *a != name).nth(1).cloned()
    };

    let fake_rows = arg_value("--rows").and_then(|s| s.parse::<usize>().ok());
    let scan_target = arg_value("--scan").map(PathBuf::from);
    let focus_search = args.iter().any(|a| a == "--focus-search");
    let start_mode = arg_value("--mode").and_then(|s| s.parse::<i32>().ok());
    let open_playlist = arg_value("--open-playlist");
    let open_game = arg_value("--open-game");

    // A bare path means "play this". The .desktop file declares MIME types, so
    // a file manager or another app can hand us a track directly, and that has
    // to do the obvious thing.
    let open_target = args
        .iter()
        .skip(1)
        .find(|a| !a.starts_with('-'))
        .map(PathBuf::from)
        .filter(|p| p.is_file());

    // Headless self-update: check, install, exit. No window, no instance
    // claim — a cron job or an ssh session can keep a player fresh with one
    // order, and it doubles as the way to exercise the whole update path
    // without a compositor.
    if args.iter().any(|a| a == "--update") {
        let (tx, rx) = std::sync::mpsc::channel::<update::UpdateMsg>();
        eprintln!("comprobando (v{} local)…", update::CURRENT_VERSION);
        update::spawn_check(tx.clone());
        match rx.recv() {
            Ok(update::UpdateMsg::UpToDate) => eprintln!("al día"),
            Ok(update::UpdateMsg::Available { version, url }) => {
                eprintln!("v{version} disponible; descargando…");
                update::spawn_install(tx, version, url);
                match rx.recv() {
                    Ok(update::UpdateMsg::Installed(v)) => eprintln!("v{v} instalada"),
                    Ok(update::UpdateMsg::Error(e)) => {
                        eprintln!("{e}");
                        std::process::exit(1);
                    }
                    _ => {}
                }
            }
            Ok(update::UpdateMsg::Error(e)) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
            _ => {}
        }
        return Ok(());
    }

    // One instance. A second launch delivers its intent to the first — the
    // file it was handed, or just "come to the front" — and exits.
    let instance = match single::claim(&match &open_target {
        Some(p) => format!("play {}\n", p.display()),
        None => "raise\n".to_string(),
    }) {
        single::Start::Primary(i) => i,
        single::Start::Secondary => {
            eprintln!("ya hay un Tunante abierto; le paso el encargo");
            return Ok(());
        }
    };

    let dbfile = store::resolve()?;
    let db = Database::new(&dbfile)?;
    let net = netsetup::start(&dbfile, &db);

    if let Some(folder) = &scan_target {
        if tunante_core::netroot::is_in_mirror(folder) {
            eprintln!("{} está dentro de la caché de carpetas de red; no se escanea", folder.display());
            std::process::exit(2);
        }
        eprintln!("escaneando {}…", folder.display());
        let id = format!("{:x}", folder.to_string_lossy().len());
        let _ = db.add_monitored_folder(&id, &folder.to_string_lossy());

        let mut last_shown = 0usize;
        let added = tunante_helper::scan::scan_folder_with(&db, folder, &probe_opts(&db), |p| {
            // One line per 25 files: enough to see it moving, few enough that
            // the terminal is not the bottleneck on a collection of thousands.
            if p.scanned - last_shown >= 25 || p.scanned == p.total {
                last_shown = p.scanned;
                eprintln!(
                    "  {}/{}  añadidas {}  fallidas {}  — {}",
                    p.scanned, p.total, p.added, p.failed, p.current
                );
            }
        })?;
        eprintln!("escaneo terminado: {added} pistas");
    }

    // A stable toplevel app_id / WM_CLASS, set before the window is created, so
    // the compositor matches tunante.desktop (StartupWMClass=tunante) and
    // dresses the window in its icon instead of a placeholder. Wayland has no
    // per-window icon to set directly; the .desktop is the way in. Keeps
    // Slint's own backend/renderer selection — this only adds the hook.
    #[cfg(target_os = "linux")]
    {
        use slint::winit_030::winit::platform::wayland::WindowAttributesExtWayland;
        use slint::winit_030::winit::platform::x11::WindowAttributesExtX11;
        let _ = slint::BackendSelector::new()
            .with_winit_window_attributes_hook(|attrs| {
                let attrs = WindowAttributesExtWayland::with_name(attrs, "tunante", "tunante");
                WindowAttributesExtX11::with_name(attrs, "tunante", "tunante")
            })
            .select();
    }

    let ui = AppWindow::new()?;

    // i18n: choose the UI language. A saved override wins; otherwise the system
    // locale. The source strings are Spanish and are bundled as the fallback, so
    // a Spanish (or unshipped) locale keeps them and only a shipped `.po` for
    // another language switches. Must run after the first component exists.
    {
        let saved = db.get_setting("language").ok().flatten().unwrap_or_default();
        apply_language(&saved);
        // The Rust-side catalog (column headers, tray menu) for the same lang.
        tunante_core::i18n::init(&resolved_language(&saved));
        ui.set_language_label(SharedString::from(language_label(&saved)));
    }

    // The palette always had both values; this is just the switch. Persisted
    // under the desktop's key, so the unified database keeps one opinion.
    // Three states now: dark, light, or follow the system through the portal.
    theme_watch::start();
    let theme_mode = Rc::new(std::cell::Cell::new(
        match db.get_setting("theme").ok().flatten().as_deref() {
            Some("light") => 1u8,
            Some("system") => 2,
            _ => 0,
        },
    ));
    let dark = match theme_mode.get() {
        1 => false,
        2 => theme_watch::prefers_dark().unwrap_or(true),
        _ => true,
    };
    ui.global::<Theme>().set_dark(dark);
    ui.set_theme_label(SharedString::from(theme_mode_label(theme_mode.get())));
    ui.set_theme_mode(theme_mode.get() as i32);

    // The tray runs its own GTK thread; clicks come back through tray::poll()
    // in the UI timer, beside the MPRIS commands they resemble.
    let tray_style = match db
        .get_setting("tray_icon_style")
        .ok()
        .flatten()
        .as_deref()
    {
        Some("symbolic") => 1u8,
        Some("logo") => 2,
        _ => 0,
    };
    // The tray can be turned off entirely. Spawning it is a startup decision —
    // the GTK thread cannot be torn down cleanly at runtime — so toggling this
    // takes effect on the next launch. Close-to-tray is inert without it.
    let show_in_tray = db
        .get_setting("show_in_tray")
        .ok()
        .flatten()
        .map(|v| v != "false")
        .unwrap_or(true);
    if show_in_tray {
        // Where the icon was the last time anyone clicked it, so the volume
        // panel opens beside it from the first notch of this session rather
        // than after the first click of it. See `tray::icon_pos`.
        if let (Ok(Some(x)), Ok(Some(y))) = (db.get_setting("tray_icon_x"), db.get_setting("tray_icon_y")) {
            if let (Ok(x), Ok(y)) = (x.parse::<i32>(), y.parse::<i32>()) {
                tray::set_icon_pos(x, y);
            }
        }
        tray::spawn(tray_style);
        // Hiding to the tray destroys the window on Wayland; KWin needs
        // telling where the new one goes, or it comes back centred.
        placement::spawn();
        // And put the volume panel's surface up now, empty: the compositor
        // animates a surface into existence, and doing it here means the first
        // notch of the session does not arrive with a zoom.
        #[cfg(all(target_os = "linux", feature = "tray"))]
        osd_layer::prime(tray::icon_pos());
    }
    ui.set_show_in_tray(show_in_tray);
    ui.set_tray_style_label(SharedString::from(tray_style_label(tray_style)));

    if focus_search {
        ui.set_autofocus_search(true);
        ui.set_tab(2);
    }

    // Same reason --mode exists: this compositor refuses synthetic clicks, so
    // "does the settings screen draw right?" is only answerable by starting on
    // it. 0 Sonando · 1 Cola · 2 Biblioteca · 3 Ajustes.
    if let Some(tab) = arg_value("--tab").and_then(|s| s.parse::<i32>().ok()) {
        ui.set_tab(tab.clamp(0, 3));
    }

    // --- First run: choose the folders --------------------------------------
    //
    // With nothing monitored there is no library to show, so the picker replaces
    // the whole shell rather than sitting behind three empty tabs.
    let picker = Rc::new(RefCell::new(picker::Picker::new()));
    let picker_model = Rc::new(VecModel::from(Vec::<FolderEntry>::new()));
    ui.set_picker_entries(ModelRc::from(picker_model.clone()));

    let refresh_picker = {
        let (picker, picker_model) = (picker.clone(), picker_model.clone());
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let p = picker.borrow();
            picker_model.set_vec(
                p.entries()
                    .into_iter()
                    .map(|e| FolderEntry {
                        name: SharedString::from(e.name),
                        path: SharedString::from(e.path.to_string_lossy().to_string()),
                        chosen: e.chosen,
                    })
                    .collect::<Vec<_>>(),
            );
            ui.set_picker_path(SharedString::from(p.cwd.to_string_lossy().to_string()));
            ui.set_picker_chosen(p.chosen.len() as i32);
        }
    };
    let refresh_picker = Rc::new(refresh_picker);

    // The desktop's folder dialog reports here; the 500 ms timer drains it.
    let (dialog_tx, dialog_rx) = std::sync::mpsc::channel::<Vec<PathBuf>>();

    // --- The desktop onboarding's state ----------------------------------------
    // The folders it will scan, seeded with where the music most plausibly is.
    let onboard_folders: Rc<VecModel<SharedString>> = Rc::new(VecModel::from(
        filedialog::default_music_dir()
            .map(|p| vec![SharedString::from(p.to_string_lossy().to_string())])
            .unwrap_or_default(),
    ));
    ui.set_onboard_folders(ModelRc::from(onboard_folders.clone()));
    ui.set_language_names(ModelRc::from(Rc::new(VecModel::from(
        UI_LANGS.iter().map(|(_, n)| SharedString::from(*n)).collect::<Vec<_>>(),
    ))));
    {
        let cur = db.get_setting("language").ok().flatten().unwrap_or_default();
        ui.set_language_index(UI_LANGS.iter().position(|(c, _)| *c == cur).unwrap_or(0) as i32);
    }
    ui.set_check_updates(get_bool_setting(&db, "ask_updates_on_startup", true));

    // The desktop preferences dialog's drop-down lists: every option, named by
    // the same functions that name the current value, so picking one and
    // reading the label back agree to the character.
    {
        let strings = |v: Vec<String>| {
            ModelRc::from(Rc::new(VecModel::from(v.into_iter().map(SharedString::from).collect::<Vec<_>>())))
        };
        ui.set_tray_click_options(strings(
            ["toggle", "play_pause", "stop", "next_track", "next_track_with_fade"].iter().map(|k| tray_click_label(k)).collect(),
        ));
        ui.set_tray_style_options(strings((0..3u8).map(tray_style_label).collect()));
        ui.set_cover_fit_options(strings((0..5).map(cover_fit_label).collect()));
        ui.set_rating_priority_options(strings(
            ["file,folder,db", "folder,file,db", "db,file,folder"].iter().map(|k| rating_priority_label(Some(k))).collect(),
        ));
        ui.set_vgm_loops_options(strings(
            [None, Some(1.0), Some(2.0), Some(3.0), Some(5.0), Some(10.0)].into_iter().map(vgm_loops_label).collect(),
        ));
        ui.set_language_options(strings(
            UI_LANGS.iter().map(|(c, n)| if c.is_empty() { tunante_core::i18n::tr("Sistema") } else { n.to_string() }).collect(),
        ));
    }

    // The library tab, either from the real database or from generated rows.
    let roots: Vec<PathBuf> = db
        .get_monitored_folders()?
        .into_iter()
        .map(|f| PathBuf::from(f.path))
        .collect();

    let first_run = roots.is_empty();
    // Cloned rather than moved: the console view needs the roots again to answer
    // "everything of this console", which is a query across the whole library.
    let tree = Rc::new(RefCell::new(library::Tree::new(roots.clone())));
    // The expanded folders survive the restart, under the old key.
    if let Ok(Some(saved)) = db.get_setting("files_expanded_folders") {
        tree.borrow_mut()
            .set_expanded_paths(saved.split('\n').map(str::to_string));
    }
    let rows_model = Rc::new(VecModel::from(Vec::<LibraryRow>::new()));

    let db = Rc::new(db);
    // Network sources: add/edit/remove, refreshes and pins (netui.rs).
    let netui = Rc::new(netui::NetUi::new(net.as_ref(), &dbfile));
    netview::install(netui.clone(), &db);

    if let Some(n) = fake_rows {
        rows_model.set_vec(generated_rows(n));
    } else {
        rows_model.set_vec(to_ui_rows(&tree.borrow().rows(&db)));
    }

    ui.set_library_total(rows_model.row_count() as i32);
    ui.set_library_rows(ModelRc::from(rows_model.clone()));

    let grid_model = Rc::new(VecModel::from(Vec::<GridLine>::new()));
    let art_cache: Rc<RefCell<Vec<(String, slint::Image)>>> = Rc::new(RefCell::new(Vec::new()));
    // Grid cover art, decoded off the UI thread. Building a grid used to read a
    // directory and decode a full-size image for every card before the view
    // could paint — a thousand cards meant a thousand blocking decodes. Now the
    // grid paints at once with blank art and a worker fills each card in.
    //   art_req:  UI → worker, folders whose cover to decode.
    //   art_done: worker → UI, the decoded RGBA.
    //   art_seen: folders already requested, so a rebuild does not ask twice.
    //   art_pos:  folder → the (line, col) cards waiting on it.
    //   art_lines: each grid line's cell model, so a card can be filled in place.
    let (art_req_tx, art_req_rx) = std::sync::mpsc::channel::<String>();
    let (art_done_tx, art_done_rx) =
        std::sync::mpsc::channel::<(String, u32, u32, Vec<u8>)>();
    let art_seen: Rc<RefCell<std::collections::HashSet<String>>> =
        Rc::new(RefCell::new(std::collections::HashSet::new()));
    let art_pos: Rc<RefCell<std::collections::HashMap<String, Vec<(usize, usize)>>>> =
        Rc::new(RefCell::new(std::collections::HashMap::new()));
    let art_lines: Rc<RefCell<Vec<Rc<VecModel<GridCell>>>>> =
        Rc::new(RefCell::new(Vec::new()));
    std::thread::spawn(move || {
        while let Ok(dir) = art_req_rx.recv() {
            let dir_path = std::path::Path::new(&dir);
            let decoded = library::folder_image(dir_path)
                .and_then(|p| std::fs::read(p).ok())
                .and_then(|bytes| image::load_from_memory(&bytes).ok())
                // No cover file: fall back to the embedded art of the first
                // tag-carrying track, the way Now Playing does — an MP3/FLAC OST
                // keeps its cover in the tag, not as a folder image. Only the
                // rich formats are probed, so chiptune folders (which never have
                // embedded art) do not spawn a decoder for nothing.
                .or_else(|| {
                    first_embedded_art_candidate(dir_path).and_then(|f| {
                        tunante_helper::artwork(&f, std::time::Duration::from_secs(5))
                            .as_deref()
                            .and_then(|uri| uri.split(',').nth(1))
                            .and_then(|b64| {
                                use base64::Engine;
                                base64::engine::general_purpose::STANDARD
                                    .decode(b64.as_bytes())
                                    .ok()
                            })
                            .and_then(|bytes| image::load_from_memory(&bytes).ok())
                    })
                })
                .map(|d| d.thumbnail(ART_SIDE, ART_SIDE).to_rgba8());
            // Send even a miss (empty bytes), so the UI stops waiting on it.
            let (w, h, bytes) = match decoded {
                Some(rgba) => (rgba.width(), rgba.height(), rgba.into_raw()),
                None => (0, 0, Vec::new()),
            };
            if art_done_tx.send((dir, w, h, bytes)).is_err() {
                return;
            }
        }
    });
    // Set by the cover-download worker, acted on by the UI timer.
    //
    // The cache is an `Rc` owned by the UI thread and the download runs on its
    // own, so this is the handover. It matters because the cache remembers
    // *misses* too: without clearing it, every folder the run just gave a cover
    // to keeps showing the placeholder until the app restarts.
    let art_dirty = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    ui.set_library_grid_lines(ModelRc::from(grid_model.clone()));

    // Two playlist models, not one. The picker that "add to a playlist" opens has
    // to show every playlist even while the search box is narrowing the Listas
    // view, and filtering a single shared model would hide playlists from it
    // without ever saying why.
    let playlists_model = Rc::new(VecModel::from(Vec::<PlaylistRow>::new()));
    let all_playlists_model = Rc::new(VecModel::from(Vec::<PlaylistRow>::new()));
    ui.set_playlists(ModelRc::from(playlists_model.clone()));
    ui.set_all_playlists(ModelRc::from(all_playlists_model.clone()));

    let views = Views {
        rows: rows_model.clone(),
        grid: grid_model.clone(),
        playlists: playlists_model.clone(),
        all_playlists: all_playlists_model.clone(),
        art: art_cache.clone(),
        art_req: art_req_tx.clone(),
        art_seen: art_seen.clone(),
        art_pos: art_pos.clone(),
        art_lines: art_lines.clone(),
    };

    // El primer dibujado del árbol no pasa por `refresh_library`, así que el
    // selector de listas estaría vacío hasta el primer toque.
    refresh_playlists(&db, &views, "");

    // --- The watcher: the scan that never ends -------------------------------
    //
    // The machinery lives in `tunante_helper::watch`; this app plugs in its
    // two opinions: the shared static extension list, and a probe-based
    // re-read — out of process, like everything else it decodes. The handler
    // runs on the watcher's thread with its own connection (WAL lets the two
    // coexist); the UI hears about it through a flag the timer drains.
    let library_dirty = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Track paths a drop on the window just added, for the timer to show.
    let dropped_tracks: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let watcher = {
        let dirty = library_dirty.clone();
        let dbfile_w = dbfile.clone();
        let mut wdb: Option<Database> = None;
        Rc::new(RefCell::new(tunante_helper::watch::FolderWatcher::new(
            |p| tunante_core::vgm_path::is_audio_file(p),
            move |change, path| {
                if wdb.is_none() {
                    wdb = Database::new(&dbfile_w).ok();
                }
                let Some(db) = wdb.as_ref() else { return };
                let path_str = path.to_string_lossy().to_string();
                match change {
                    tunante_helper::watch::FileChange::Modified => {
                        // Probe first: a read that fails must not cost the
                        // rows we already had. Same knobs as the scanner, read
                        // from this thread's own connection.
                        let Ok(values) = tunante_helper::probe_with(
                            path,
                            tunante_helper::scan::PROBE_TIMEOUT,
                            &probe_opts(db),
                        ) else {
                            return;
                        };
                        let _ = db.remove_tracks_by_base_path(&path_str);
                        for v in values {
                            if let Ok(track) =
                                serde_json::from_value::<tunante_core::db::models::Track>(v)
                            {
                                let _ = db.insert_track(&track);
                            }
                        }
                    }
                    tunante_helper::watch::FileChange::Removed => {
                        let _ = db.remove_tracks_by_base_path(&path_str);
                    }
                }
                dirty.store(true, std::sync::atomic::Ordering::Relaxed);
            },
        )))
    };
    // Watch every monitored folder that asks for it. Re-run after any scan:
    // start_watching an already-watched path is a cheap re-watch, and a scan
    // is exactly when the folder list can have grown.
    let sync_watches = {
        let (db, watcher) = (db.clone(), watcher.clone());
        Rc::new(move || {
            let mut w = watcher.borrow_mut();
            let folders = db.get_monitored_folders().unwrap_or_default();
            // Both directions: a folder removed or un-watched in Ajustes
            // stops being listened to, not just new ones starting.
            for path in w.watched() {
                let keep = folders
                    .iter()
                    .any(|f| f.path == path && f.watching_enabled);
                if !keep {
                    let _ = w.stop_watching(&path);
                }
            }
            for f in &folders {
                if f.watching_enabled && !tunante_core::netroot::is_in_mirror_str(&f.path) {
                    if let Err(e) = w.start_watching(&f.path) {
                        eprintln!("no se pudo vigilar {}: {e}", f.path);
                    }
                }
            }
        })
    };
    sync_watches();

    // Instruments: land on a view directly instead of tapping to reach it.
    if start_mode.is_some() || open_playlist.is_some() || open_game.is_some() {
        let mode = if open_game.is_some() { 3 } else { start_mode.unwrap_or(3) };
        {
            let mut t = tree.borrow_mut();
            t.mode = library::Mode::from_index(mode);
            t.nav.clear();
            // Inside a game, which is the one level nothing could reach from a
            // script. Every other view is one `--mode` away, but a game is a
            // row you have to press, and this desktop's compositor refuses
            // synthetic clicks: XTEST will not move the pointer and winit
            // ignores XSendEvent. So the same door the playlist instrument
            // uses, for the same reason.
            //
            // The `juego:` prefix is not a detail the caller should know, so it
            // is added here rather than asked for.
            if let Some(name) = &open_game {
                t.mode = library::Mode::Games;
                t.nav.push(format!("juego:{name}"));
                // Says so when there is no such game, the way the playlist
                // instrument does. Landing on a silently empty level looks
                // exactly like the bug this exists to rule out.
                if t.grid_tracks(&db, library::Mode::Games).is_empty() {
                    eprintln!("no hay ningún juego llamado «{name}»");
                }
            }
            if let Some(name) = &open_playlist {
                if let Some(p) = db
                    .get_playlists()
                    .unwrap_or_default()
                    .into_iter()
                    .find(|p| p.name == *name)
                {
                    t.mode = library::Mode::Playlists;
                    t.nav.push(p.id);
                } else {
                    eprintln!("no hay ninguna lista llamada «{name}»");
                }
            }
        }
        ui.set_library_mode(if open_playlist.is_some() { 4 } else { mode });
        ui.set_tab(2);
        refresh_library(&ui, &tree, &db, &views);
    }

    // Nothing monitored and nothing generated means a first run.
    if first_run && fake_rows.is_none() {
        ui.set_setup_mode(true);
        refresh_picker();
    }

    {
        let (picker, refresh) = (picker.clone(), refresh_picker.clone());
        let model = picker_model.clone();
        ui.on_picker_enter(move |i| {
            if let Some(e) = model.row_data(i as usize) {
                picker.borrow_mut().enter(std::path::Path::new(&e.path.to_string()));
                refresh();
            }
        });
    }
    {
        let (picker, refresh) = (picker.clone(), refresh_picker.clone());
        let model = picker_model.clone();
        ui.on_picker_toggle(move |i| {
            if let Some(e) = model.row_data(i as usize) {
                picker.borrow_mut().toggle(std::path::Path::new(&e.path.to_string()));
                refresh();
            }
        });
    }
    {
        let (picker, refresh) = (picker.clone(), refresh_picker.clone());
        ui.on_picker_up(move || {
            picker.borrow_mut().up();
            refresh();
        });
    }

    // Progress from the scanning thread. `None` means it finished.
    // (scanned, total, added) while it runs; `None` when it finishes.
    let (scan_tx, scan_rx) = std::sync::mpsc::channel::<Option<(usize, usize, usize)>>();
    // Raised by the modal's "Cancelar"; every scan thread resets it as it starts
    // and polls it per file.
    let scan_cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Whether the scan now running is the quiet one. Read by the timer, which
    // otherwise opens the modal the moment any progress arrives.
    let scan_quiet = Rc::new(std::cell::Cell::new(false));
    {
        let cancel = scan_cancel.clone();
        ui.on_scan_cancelled(move || cancel.store(true, std::sync::atomic::Ordering::Relaxed));
    }

    // Register folders as roots and scan them. Shared by the phone picker, the
    // desktop onboarding and "Añadir carpeta" in Ajustes, so there is one way
    // a folder joins the library.
    let adopt_folders: Rc<dyn Fn(&AppWindow, Vec<PathBuf>, bool)> = {
        let db = db.clone();
        let scan_tx = scan_tx.clone();
        let dbfile = dbfile.clone();
        let scan_cancel = scan_cancel.clone();
        Rc::new(move |ui: &AppWindow, folders: Vec<PathBuf>, watch: bool| {
            // The network mirror is the cache's, never a local root.
            let folders: Vec<PathBuf> =
                folders.into_iter().filter(|f| !tunante_core::netroot::is_in_mirror(f)).collect();
            if folders.is_empty() {
                return;
            }
            for folder in &folders {
                // A fresh id each time: the old `root-{i}` numbering collided
                // with INSERT OR IGNORE the second time a folder was added.
                let id = uuid::Uuid::new_v4().to_string();
                let _ = db.add_monitored_folder(&id, &folder.to_string_lossy());
                let _ = db.toggle_folder_watching(&id, watch);
            }

            ui.set_setup_mode(false);
            ui.set_scan_status(tunante_core::i18n::tr("Analizando…").into());

            // Its own connection on its own thread. SQLite is in WAL mode, so a
            // second writer is fine, and the alternative — scanning on the UI
            // thread — freezes the app for the length of a real collection.
            let (tx, dbfile) = (scan_tx.clone(), dbfile.clone());
            let cancel = scan_cancel.clone();
            cancel.store(false, std::sync::atomic::Ordering::Relaxed);
            std::thread::spawn(move || {
                // Whatever happens on this thread — a panic included — the
                // finish is reported, or the modal would sit there for ever.
                struct Finished(std::sync::mpsc::Sender<Option<(usize, usize, usize)>>);
                impl Drop for Finished {
                    fn drop(&mut self) {
                        let _ = self.0.send(None);
                    }
                }
                let _finished = Finished(tx.clone());
                let Ok(db) = Database::new(&dbfile) else {
                    return;
                };
                for folder in folders {
                    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    let _ = tunante_helper::scan::scan_folder_cancellable(&db, &folder, &probe_opts(&db), &cancel, |p| {
                        let _ = tx.send(Some((p.scanned, p.total, p.added)));
                    });
                }
            });
        })
    };

    {
        let (picker, adopt) = (picker.clone(), adopt_folders.clone());
        let weak = ui.as_weak();
        ui.on_picker_done(move || {
            let Some(ui) = weak.upgrade() else { return };
            let chosen: Vec<PathBuf> = picker.borrow().chosen.iter().cloned().collect();
            adopt(&ui, chosen, true);
        });
    }

    // --- The desktop onboarding ------------------------------------------------
    {
        let tx = dialog_tx.clone();
        ui.on_onboard_add_folder(move || {
            filedialog::pick_folders(tunante_core::i18n::tr("Elige tus carpetas de música"), tx.clone());
        });
    }
    {
        let model = onboard_folders.clone();
        ui.on_onboard_remove_folder(move |i| {
            let i = i.max(0) as usize;
            if i < model.row_count() {
                model.remove(i);
            }
        });
    }
    {
        let (db, weak) = (db.clone(), ui.as_weak());
        ui.on_set_language(move |i| {
            let Some(ui) = weak.upgrade() else { return };
            let Some((code, _)) = UI_LANGS.get(i.max(0) as usize) else { return };
            let _ = db.set_setting("language", code);
            apply_language(code);
            ui.set_language_label(SharedString::from(language_label(code)));
            ui.set_language_index(i);
        });
    }
    {
        let (db, weak) = (db.clone(), ui.as_weak());
        ui.on_toggle_check_updates(move || {
            let Some(ui) = weak.upgrade() else { return };
            // The same switch as "Avisar de actualizaciones al arrancar" in
            // Ajustes; both views show the one setting.
            let next = !ui.get_check_updates();
            ui.set_check_updates(next);
            ui.set_ask_update(next);
            let _ = db.set_setting("ask_updates_on_startup", if next { "true" } else { "false" });
        });
    }
    {
        let (model, adopt) = (onboard_folders.clone(), adopt_folders.clone());
        let weak = ui.as_weak();
        ui.on_onboard_start(move || {
            let Some(ui) = weak.upgrade() else { return };
            let folders: Vec<PathBuf> =
                (0..model.row_count()).filter_map(|i| model.row_data(i)).map(|s| PathBuf::from(s.as_str())).collect();
            let watch = ui.get_onboard_watch();
            ui.set_tab(2);
            adopt(&ui, folders, watch);
        });
    }
    {
        // "Borrar toda la configuración y reiniciar", in Ajustes. Removes the
        // whole data directory — database, session, settings, downloaded
        // covers — for both the current location and the old desktop's one
        // (store.rs adopts that database, so it is this app's configuration
        // too). Then a fresh process, which finds nothing and shows the first
        // run. The socket goes first so the child becomes primary instead of
        // handing off to this process while it is still on its way out.
        let dbfile = dbfile.clone();
        let weak = ui.as_weak();
        ui.on_reset_app(move || {
            if let Some(base) = dbfile.parent().and_then(|d| d.parent()) {
                for dir in ["tunante", "com.tunante.app"] {
                    let _ = std::fs::remove_dir_all(base.join(dir));
                }
            }
            // Same reasoning as the restart button: go only once a
            // replacement is actually up, and say so if it is not.
            match relaunch() {
                Ok(()) => std::process::exit(0),
                Err(e) => {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_update_status(SharedString::from(e));
                    }
                }
            }
        });
    }
    {
        // "Ahora no": an empty library is a legitimate place to start; the
        // Ajustes tab has the same button for later.
        let weak = ui.as_weak();
        ui.on_onboard_skip(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_setup_mode(false);
            ui.set_tab(2);
        });
    }

    // The player owns the audio output for the whole session: one ALSA client,
    // never handed back, because re-taking the device on a track change is what
    // makes the gap between tracks audible.
    let player = Rc::new(RefCell::new(player::Player::new().ok()));
    if let (Some(p), Some(n)) = (player.borrow_mut().as_mut(), net.as_ref()) {
        p.set_net(n.clone());
        p.set_prefetch(netsetup::prefetch_setting(&db));
    }
    if player.borrow().is_none() {
        eprintln!("aviso: no hay salida de audio; la interfaz funciona, el sonido no");
    }

    // Re-apply the remembered output device. Best-effort on purpose: if the
    // device is gone the engine already falls back to the system default, and
    // the label still shows what was asked for so the user can see why.
    {
        let stored = db
            .get_setting("audio_output_device")
            .ok()
            .flatten()
            .unwrap_or_else(|| "system".to_string());
        if stored != "system" {
            let sel = tunante_audio::OutputSelection::from_setting(&stored);
            if let Some(p) = player.borrow_mut().as_mut() {
                if let Err(e) = p.engine_mut().set_output_selection(sel) {
                    eprintln!("no se pudo abrir la salida guardada ({stored}): {e}");
                }
            }
        }
        ui.set_output_label(SharedString::from(output_label(&stored)));
    }

    // The crossfade: same keys the desktop persisted. The timer only exists
    // while a fade is in flight — the kick starts it, Idle stops it, so the
    // phone never pays 40 wakeups a second for a feature at rest.
    let crossfade_secs: i32 = db
        .get_setting("fade_seconds")
        .ok()
        .flatten()
        .and_then(|v| v.parse::<f32>().ok())
        .map(|v| v.round() as i32)
        .unwrap_or(2)
        .clamp(0, 10);
    let crossfade_on = db
        .get_setting("fade_on_track_change")
        .ok()
        .flatten()
        .map(|v| v == "true")
        .unwrap_or(false);
    ui.set_crossfade_secs(if crossfade_on { crossfade_secs } else { 0 });
    {
        let fade_timer = Rc::new(slint::Timer::default());
        if let Some(p) = player.borrow_mut().as_mut() {
            let engine = p.engine_mut();
            engine.set_fade_on_track_change(crossfade_on);
            engine.set_fade_seconds(crossfade_secs as f32);
        }
        let (timer, player_k) = (fade_timer.clone(), player.clone());
        let kick = move || {
            let (timer_inner, player) = (timer.clone(), player_k.clone());
            timer.start(
                slint::TimerMode::Repeated,
                std::time::Duration::from_millis(25),
                move || {
                    let active = player
                        .borrow_mut()
                        .as_mut()
                        .map(|p| p.tick_fade())
                        .unwrap_or(false);
                    if !active {
                        timer_inner.stop();
                    }
                },
            );
        };
        if let Some(p) = player.borrow_mut().as_mut() {
            p.set_fade_kick(kick);
        }
    }

    // The DSP chain: same JSON, same `dsp_config` key the desktop persists,
    // so when the two databases become one the equalizer simply carries over.
    let dsp_config = Rc::new(RefCell::new(
        db.get_setting("dsp_config")
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str::<tunante_core::dsp::DspConfig>(&s).ok())
            .unwrap_or_default(),
    ));
    let push_dsp_ui = |ui: &AppWindow, c: &tunante_core::dsp::DspConfig| {
        ui.set_eq_enabled(c.eq_enabled);
        ui.set_eq_low(c.eq_low_db);
        ui.set_eq_mid(c.eq_mid_db);
        ui.set_eq_high(c.eq_high_db);
        ui.set_preamp_db(c.preamp_db);
        ui.set_dsp_mono(c.mono);
        ui.set_dsp_mono_compensate(c.mono_compensate);
        ui.set_dsp_mono_phase(c.mono_phase_safe);
        ui.set_dsp_limiter(c.limiter);
        ui.set_dsp_balance(c.balance);
        ui.set_dsp_width(c.width);
        ui.set_dsp_status(SharedString::from(dsp_status(c)));
    };
    {
        let c = dsp_config.borrow();
        if let Some(p) = player.borrow_mut().as_mut() {
            c.apply_to(p.engine_mut().dsp());
        }
        push_dsp_ui(&ui, &c);
        ui.set_dsp_status(SharedString::from(dsp_status(&c)));
    }
    ui.set_rating_priority_label(SharedString::from(rating_priority_label(
        db.get_setting("rating_source_priority")
            .ok()
            .flatten()
            .as_deref(),
    )));

    let queue_model = Rc::new(VecModel::from(Vec::<QueueRow>::new()));
    ui.set_queue_rows(ModelRc::from(queue_model.clone()));

    // --- Restore the last session -------------------------------------------
    let saved = session::Session::load(&db);
    // Kept aside: `saved` is shadowed further down, and the list reopens later.
    let saved_scope: Option<String> = saved.scope.clone();
    ui.set_volume(saved.volume);
    ui.set_shuffle(saved.shuffle);
    ui.set_repeat(saved.repeat as i32);
    ui.set_loop_count(
        db.get_setting("mini.loop_count")
            .ok()
            .flatten()
            .and_then(|s| s.parse().ok())
            .unwrap_or(2),
    );
    if let Some(p) = player.borrow_mut().as_mut() {
        p.set_continue_from_queue(
            db.get_setting("continue_from_queue")
                .ok()
                .flatten()
                .map(|v| v == "true")
                .unwrap_or(false),
        );
    }
    ui.set_continue_queue(
        db.get_setting("continue_from_queue")
            .ok()
            .flatten()
            .map(|v| v == "true")
            .unwrap_or(false),
    );
    ui.set_loop_max_mins(
        db.get_setting("loop_max_seconds")
            .ok()
            .flatten()
            .and_then(|v| v.parse::<i32>().ok())
            .map(|s| s / 60)
            .unwrap_or(0),
    );
    ui.set_slow_scan(
        db.get_setting("fast_scan")
            .ok()
            .flatten()
            .map(|v| v == "false")
            .unwrap_or(false),
    );
    ui.set_short_filter_secs({
        let secs: i64 = db
            .get_setting("mini.short_filter_secs")
            .ok()
            .flatten()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if let Some(p) = player.borrow_mut().as_mut() {
            p.set_short_filter(secs * 1000);
        }
        // And out of every listing too, not just out of what plays next.
        db.set_hide_shorter_than_ms(secs * 1000);
        secs as i32
    });
    ui.set_fade_seconds(
        db.get_setting("mini.fade_seconds")
            .ok()
            .flatten()
            .and_then(|s| s.parse().ok())
            .unwrap_or(8),
    );
    ui.set_library_summary(SharedString::from(format!(
        "{}",
        db.get_monitored_folders().map(|f| f.len()).unwrap_or(0)
    )));

    if let Some(p) = player.borrow_mut().as_mut() {
        p.set_volume(saved.volume);
        if let Some(v) = db
            .get_setting("vgm_loop_count")
            .ok()
            .flatten()
            .and_then(|v| v.parse::<f64>().ok())
        {
            p.engine_mut().set_vgm_loop_count(v);
        }
        p.set_loop_settings(
            ui.get_loop_count().max(1) as u32,
            ui.get_fade_seconds() as u64 * 1000,
        );
        p.set_shuffle(saved.shuffle);
        p.set_repeat(match saved.repeat {
            1 => tunante_core::RepeatMode::All,
            2 => tunante_core::RepeatMode::One,
            _ => tunante_core::RepeatMode::Off,
        });
    }

    // Restore where you were, paused. Resuming *playing* on launch would be a
    // phone suddenly making noise in a pocket, which is never what was meant.
    if open_target.is_none() {
        if let Some(path) = saved.track_path.clone() {
            // The list it was playing through, as it was — the track in it,
            // or, when a filter had hidden it, playing outside it with the
            // list resuming where it would have. The track's folder only when
            // there is no such list saved or it lost track of the song.
            let (saved_list, saved_resume) = session::load_context(&db);
            let mut outside = None;
            let mut tracks = Vec::new();
            if !saved_list.is_empty() {
                let all = db.get_all_tracks().unwrap_or_default();
                let by_path: std::collections::HashMap<&str, &tunante_core::db::models::Track> =
                    all.iter().map(|t| (t.path.as_str(), t)).collect();
                tracks = saved_list
                    .iter()
                    .filter_map(|p| by_path.get(p.as_str()).map(|t| (*t).clone()))
                    .collect();
                if !tracks.iter().any(|t| t.path == path) {
                    outside = saved_resume
                        .zip(by_path.get(path.as_str()))
                        .map(|(k, t)| ((*t).clone(), k));
                }
            }
            if !tracks.iter().any(|t| t.path == path) && outside.is_none() {
                let folder = std::path::Path::new(tunante_core::vgm_path::parse_vgm_path(&path).0)
                    .parent()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                tracks = library::folder_context(&db, &folder);
            }
            let start = tracks.iter().position(|t| t.path == path);
            if start.is_some() || outside.is_some() {
                // Opt-in resume: only if the user asked, the app was playing
                // when it went away, and that was less than five minutes ago.
                let resume = db
                    .get_setting("resume_playback_on_open")
                    .ok()
                    .flatten()
                    .map(|v| v == "true")
                    .unwrap_or(false)
                    && db.get_setting("mini.was_playing").ok().flatten().as_deref() == Some("true")
                    // Used to be five minutes, hard-coded. Now the configurable
                    // "resume only if less than N hours passed" (default 6;
                    // 0 = always) — a mid-song resume a day later is noise.
                    && saved.resume_allowed(&db);
                if let Some(p) = player.borrow_mut().as_mut() {
                    // Paused-or-not and the position travel down the start
                    // chain, so a remote track still downloading (or offline)
                    // keeps them instead of a pause and seek landing elsewhere.
                    let played = match (start, outside) {
                        (Some(i), _) => {
                            p.set_tracks(tracks);
                            p.play_index_at(i, resume, saved.position_ms)
                        }
                        (None, Some((t, k))) => p.play_outside_at(t, tracks, k, resume, saved.position_ms),
                        (None, None) => unreachable!("checked above"),
                    };
                    if played.is_ok() {
                        push_now_playing(&ui, p);
                    }
                    refresh_queue(p, &queue_model);
                }
            }
        }
    }

    // Handed a file on the command line: play it, and queue its folder around
    // it, which is what anyone opening one track of an album expects. The
    // same door a second launch's `play` message comes through.
    if let Some(path) = &open_target {
        play_from_path(&ui, &db, &player, &queue_model, &path.to_string_lossy());
    }

    // The scope a track was played from, so clicking the now-playing name jumps
    // back to that exact list — Favoritos to Favoritos, a console to its console
    // — and not to a generic "what's playing" view.
    let played_scope: Rc<RefCell<Scope>> = Rc::new(RefCell::new(Scope::Library));
    // Which library list the queue was played from, and the version of the
    // queue that list made — so a search typed afterwards knows whether the
    // queue is still that list's to follow. See `follow_library`.
    let lib_ctx: Rc<RefCell<Option<(String, u64)>>> = Rc::new(RefCell::new(None));

    // --- Library: open a folder, or play a track -----------------------------
    {
        let (tree, db, rows_model, player, queue_model, views) = (
            tree.clone(),
            db.clone(),
            rows_model.clone(),
            player.clone(),
            queue_model.clone(),
            views.clone(),
        );
        let played_scope_l = played_scope.clone();
        let lib_ctx_l = lib_ctx.clone();
        let weak = ui.as_weak();

        ui.on_library_activated(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let Some(row) = rows_model.row_data(index as usize) else { return };
            let path = row.path.to_string();

            if row.is_folder {
                // A folder picked out of a search gets revealed — ancestors
                // and all — and the search clears so the tree can show it.
                if !ui.get_search().is_empty() {
                    tree.borrow_mut().reveal(&path);
                    ui.set_search(SharedString::new());
                } else {
                    tree.borrow_mut().toggle(&path);
                }
                let _ = db.set_setting(
                    "files_expanded_folders",
                    &tree.borrow().expanded_list().join("\n"),
                );
                refresh_library(&ui, &tree, &db, &views);
                return;
            }

            // Inside a playlist the context is the playlist, not the folder the
            // file happens to sit in: a playlist exists precisely to be an order
            // the disk does not have.
            let open_playlist = {
                let t = tree.borrow();
                if t.mode == library::Mode::Playlists {
                    t.nav.first().cloned()
                } else {
                    None
                }
            };

            // The folder the file sits in, worked out once: it is both the
            // queue and the list to come back to.
            let folder = std::path::Path::new(&path)
                .parent()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();

            let tracks = match &open_playlist {
                Some(id) => db.get_playlist_tracks(id).unwrap_or_default(),
                // Anywhere else the queue is the list on screen, top to
                // bottom as drawn: the folder's own files in a tree, the
                // results of a search, a game, an artist. See
                // `library::context_for` for why it is not asked of the
                // database again.
                None => {
                    let t = tree.borrow();
                    // The rows actually drawn — a search in the tree draws
                    // its hits straight into the model, bypassing the tree.
                    let only_its_folder =
                        t.mode == library::Mode::Tree && ui.get_search().trim().is_empty();
                    library::context_for(
                        &from_ui_rows(&rows_model),
                        &t.all_tracks(&db),
                        &path,
                        only_its_folder,
                    )
                }
            };

            // Where this was played FROM. Every other way into the player sets
            // this; the tree never did, so the scope kept whatever the last
            // console or playlist had left in it and clicking the name in the
            // transport walked off to a list nobody had opened for an hour.
            *played_scope_l.borrow_mut() = match &open_playlist {
                Some(id) => Scope::Playlist {
                    ids: tracks.iter().map(|t| t.id.clone()).collect(),
                    id: id.clone(),
                },
                None => Scope::Tree(folder),
            };
            // By path and not by the row index: with the search box narrowing the
            // rows, index `i` addresses the filtered list while the context here
            // is the whole playlist.
            let start = tracks.iter().position(|t| t.path == path).unwrap_or(0);

            if let Some(p) = player.borrow_mut().as_mut() {
                p.set_tracks(tracks.clone());
                *lib_ctx_l.borrow_mut() = open_playlist
                    .is_none()
                    .then(|| library_key(&tree.borrow()))
                    .map(|k| (k, p.queue().generation()));
                if let Err(e) = p.play_index(start) {
                    show_play_error(&ui, &e);
                    return;
                }
                push_now_playing(&ui, p);
                refresh_queue(p, &queue_model);
            }
        });
    }

    // --- The desktop shell's track table -------------------------------------
    //
    // Built lazily on `table-needed`: the phone never instantiates the pane, so
    // it never pays for a whole-library model. Rust owns sort and filter — the
    // UI only reports which header or row was touched — and the full
    // sort-and-rebuild was measured at 11–21 ms over 30k rows in the spike.
    let table_model = Rc::new(VecModel::from(Vec::<TableRow>::new()));
    ui.set_table_rows(ModelRc::from(table_model.clone()));
    let table_state = Rc::new(RefCell::new(TableState::default()));
    // Back to the list the resumed track came from — Favoritos, a playlist, a
    // console, a game, a folder — on both shells (jjolmo, 2026-09-05). The
    // desktop reuses the "click the now-playing name" path, which opens the
    // table on that scope and centres the track; the compact shell switches
    // the library tab and walks into the collection.
    if let Some(scope) = saved_scope.as_deref().and_then(|s| scope_from_session(s, &db)) {
        *played_scope.borrow_mut() = scope.clone();
        if ui.get_desktop() {
            ui.invoke_now_clicked();
        } else {
            let mut t = tree.borrow_mut();
            match &scope {
                Scope::Console(id) => { t.mode = library::Mode::Consoles; t.nav.push(format!("consola:{id}")); ui.set_library_mode(2); }
                Scope::Game(name) => { t.mode = library::Mode::Games; t.nav.push(format!("juego:{name}")); ui.set_library_mode(3); }
                Scope::Artist(name) => { t.mode = library::Mode::Artists; t.nav.push(format!("artista:{name}")); ui.set_library_mode(5); }
                Scope::Playlist { id, .. } => { t.mode = library::Mode::Playlists; t.nav.push(id.clone()); ui.set_library_mode(4); }
                Scope::Folder(p) | Scope::Tree(p) => { t.mode = library::Mode::Tree; t.nav.push(p.clone()); ui.set_library_mode(0); }
                _ => {}
            }
            drop(t);
            refresh_library(&ui, &tree, &db, &views);
        }
    }
    // The search box's latest text, flushed to the database by the timer —
    // a write per keystroke would be noise, the old app debounced too.
    let pending_search: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    // The table's scroll offset, persisted so the view reopens where it was.
    // `table_scroll` holds the latest live value; `table_scroll_dirty` gates
    // the debounced write; `table_scroll_restored` fires the one-shot restore.
    let saved_scroll: f32 = db
        .get_setting("table_scroll_y")
        .ok()
        .flatten()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.0);
    let table_scroll = Rc::new(std::cell::Cell::new(saved_scroll));
    let table_scroll_dirty = Rc::new(std::cell::Cell::new(false));
    let table_scroll_restored = Rc::new(std::cell::Cell::new(false));
    {
        let (ts, dirty) = (table_scroll.clone(), table_scroll_dirty.clone());
        ui.on_table_scrolled(move |y| {
            ts.set(y);
            dirty.set(true);
        });
    }
    let columns_model = Rc::new(VecModel::from(Vec::<TableColumn>::new()));
    let choices_model = Rc::new(VecModel::from(Vec::<ColumnChoice>::new()));
    ui.set_table_columns(ModelRc::from(columns_model.clone()));
    ui.set_table_column_choices(ModelRc::from(choices_model.clone()));
    {
        // Which columns, remembered. Unknown keys (an old build's) drop out.
        let mut st = table_state.borrow_mut();
        if let Ok(Some(saved)) = db.get_setting("mini.table_columns") {
            // Each entry is `key` or `key:weight` — the saved order IS the
            // display order, and a weight is a hand-resized width.
            let mut keys = Vec::new();
            for item in saved.split(',') {
                let (key, weight) = match item.split_once(':') {
                    Some((k, w)) => (k, w.parse::<f32>().ok()),
                    None => (item, None),
                };
                if !TABLE_COLUMNS.iter().any(|d| d.key == key) {
                    continue;
                }
                keys.push(key.to_string());
                if let Some(w) = weight.filter(|w| *w > 0.0) {
                    st.widths.insert(key.to_string(), w);
                }
            }
            if !keys.is_empty() {
                st.visible = keys;
            }
        }
        st.album_game_prefers_game = db
            .get_setting("album_game_prefers")
            .ok()
            .flatten()
            .map(|v| v == "game")
            .unwrap_or(false);
        st.star_mode = db
            .get_setting("star_display_mode")
            .ok()
            .flatten()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        ui.set_star_display_mode(st.star_mode);
        // The search text survives too, under the desktop's key.
        if let Ok(Some(q)) = db.get_setting("search_query") {
            if !q.is_empty() {
                st.filter = q.clone();
                ui.set_table_filter(SharedString::from(q));
            }
        }
        // The sort survives the restart too — the desktop's session keys.
        if let Ok(Some(k)) = db.get_setting("session_sort_column") {
            if TABLE_COLUMNS.iter().any(|d| d.key == k) {
                st.sort_key = k;
            }
        }
        if let Ok(Some(d)) = db.get_setting("session_sort_direction") {
            st.asc = d != "desc";
        }
        ui.set_table_sort_asc(st.asc);
        rebuild_columns(&ui, &st, &columns_model, &choices_model);
        ui.set_table_sort_col(
            st.visible.iter().position(|k| k == &st.sort_key).map(|i| i as i32).unwrap_or(-1),
        );
    }

    {
        let (db_t, st, model) = (db.clone(), table_state.clone(), table_model.clone());
        let weak = ui.as_weak();
        ui.on_table_needed(move || {
            let mut st = st.borrow_mut();
            if st.built {
                return;
            }
            st.built = true;
            st.all = db_t.get_all_tracks().unwrap_or_default();
            rebuild_table(&mut st, &model);
            if let Some(ui) = weak.upgrade() {
                ui.set_table_sort_col(
                    st.visible
                        .iter()
                        .position(|k| k == &st.sort_key)
                        .map(|i| i as i32)
                        .unwrap_or(-1),
                );
                ui.set_table_sort_asc(st.asc);
            }
        });
    }
    {
        let (st, model) = (table_state.clone(), table_model.clone());
        let weak = ui.as_weak();
        let db_s = db.clone();
        let (player_s, played_scope_s) = (player.clone(), played_scope.clone());
        ui.on_table_sorted(move |col| {
            let mut st = st.borrow_mut();
            let Some(key) = st.visible.get(col as usize).cloned() else {
                return;
            };
            st.asc = if st.sort_key == key { !st.asc } else { true };
            st.sort_key = key;
            let _ = db_s.set_setting("session_sort_column", &st.sort_key);
            let _ = db_s.set_setting(
                "session_sort_direction",
                if st.asc { "asc" } else { "desc" },
            );
            rebuild_table(&mut st, &model);
            follow_table(&st, &played_scope_s, &player_s);
            if let Some(ui) = weak.upgrade() {
                ui.set_table_sort_col(col);
                ui.set_table_sort_asc(st.asc);
            }
        });
    }
    {
        let (st, model) = (table_state.clone(), table_model.clone());
        let (cols, choices, db_c) = (columns_model.clone(), choices_model.clone(), db.clone());
        let weak = ui.as_weak();
        ui.on_table_column_toggled(move |key| {
            let Some(ui) = weak.upgrade() else { return };
            let mut st = st.borrow_mut();
            let key = key.to_string();
            if st.visible.iter().any(|k| *k == key) {
                // Never down to zero: a table with no columns is a mistake,
                // not a preference.
                if st.visible.len() > 1 {
                    st.visible.retain(|k| *k != key);
                }
            } else {
                // Arrives at the end; the user can drag it where they want.
                st.visible.push(key.clone());
            }
            let _ = db_c.set_setting("mini.table_columns", &persist_columns(&st));
            // A hidden sort column falls back to the title rather than
            // pointing at nothing.
            if !st.visible.iter().any(|k| k == &st.sort_key) {
                st.sort_key = "title".to_string();
            }
            rebuild_columns(&ui, &st, &cols, &choices);
            rebuild_table(&mut st, &model);
            ui.set_table_sort_col(
                st.visible
                    .iter()
                    .position(|k| k == &st.sort_key)
                    .map(|i| i as i32)
                    .unwrap_or(-1),
            );
        });
    }
    {
        let (db_c, st) = (db.clone(), table_state.clone());
        let (cols, choices, model) = (
            columns_model.clone(),
            choices_model.clone(),
            table_model.clone(),
        );
        let weak = ui.as_weak();
        ui.on_table_column_moved(move |from, to| {
            let Some(ui) = weak.upgrade() else { return };
            let mut st = st.borrow_mut();
            let (from, to) = (from as usize, to as usize);
            if from >= st.visible.len() || to >= st.visible.len() {
                return;
            }
            let key = st.visible.remove(from);
            st.visible.insert(to, key);
            let _ = db_c.set_setting("mini.table_columns", &persist_columns(&st));
            rebuild_columns(&ui, &st, &cols, &choices);
            // The cells travel with their headers.
            rebuild_table(&mut st, &model);
            ui.set_table_sort_col(
                st.visible
                    .iter()
                    .position(|k| k == &st.sort_key)
                    .map(|i| i as i32)
                    .unwrap_or(-1),
            );
        });
    }

    // Resize: the drag reports a cumulative offset from the press, so the
    // maths always starts from the weights snapshotted at the press — never
    // incremental, which is the difference between a steady column edge and
    // one that drifts under the pointer.
    let resize_base: Rc<RefCell<Option<(usize, f32, f32)>>> = Rc::new(RefCell::new(None));
    {
        let (st, base) = (table_state.clone(), resize_base.clone());
        ui.on_table_column_resize_started(move |ci| {
            let st = st.borrow();
            let ci = ci as usize;
            if ci + 1 >= st.visible.len() {
                // The last column has no right neighbour to trade width
                // with; its edge is the table's edge.
                *base.borrow_mut() = None;
                return;
            }
            let weight = |k: &str| {
                st.widths.get(k).copied().unwrap_or_else(|| {
                    TABLE_COLUMNS
                        .iter()
                        .find(|d| d.key == k)
                        .map(|d| d.fraction)
                        .unwrap_or(1.0)
                })
            };
            *base.borrow_mut() =
                Some((ci, weight(&st.visible[ci]), weight(&st.visible[ci + 1])));
        });
    }
    {
        let (st, base, cols) = (table_state.clone(), resize_base.clone(), columns_model.clone());
        ui.on_table_column_resized(move |_ci, dx_px, total_px| {
            let Some((ci, w_a, w_b)) = *base.borrow() else { return };
            if total_px <= 0.0 {
                return;
            }
            let mut st = st.borrow_mut();
            // Weights and shares are proportional: the sum of all weights
            // maps onto total_px, so a pixel delta converts through it.
            let total_weight: f32 = st
                .visible
                .iter()
                .map(|k| {
                    st.widths.get(k).copied().unwrap_or_else(|| {
                        TABLE_COLUMNS
                            .iter()
                            .find(|d| d.key == k)
                            .map(|d| d.fraction)
                            .unwrap_or(1.0)
                    })
                })
                .sum();
            // 16px minimum: enough for the ▶ marker, and looser than
            // the old 40px floor so narrow columns can actually be narrow.
            let min_w = 16.0 / total_px * total_weight;
            let pair = w_a + w_b;
            let new_a = (w_a + dx_px / total_px * total_weight)
                .clamp(min_w, (pair - min_w).max(min_w));
            let new_b = pair - new_a;
            let (key_a, key_b) = (st.visible[ci].clone(), st.visible[ci + 1].clone());
            st.widths.insert(key_a, new_a);
            st.widths.insert(key_b, new_b);
            // Live: only the two touched fractions move, in place.
            for (i, w) in [(ci, new_a), (ci + 1, new_b)] {
                if let Some(mut c) = cols.row_data(i) {
                    c.fraction = w / total_weight.max(0.001);
                    cols.set_row_data(i, c);
                }
            }
        });
    }
    {
        let (db_c, st, base) = (db.clone(), table_state.clone(), resize_base.clone());
        ui.on_table_column_resize_done(move || {
            if base.borrow_mut().take().is_some() {
                let st = st.borrow();
                let _ = db_c.set_setting("mini.table_columns", &persist_columns(&st));
            }
        });
    }
    {
        let (st, model) = (table_state.clone(), table_model.clone());
        let pending = pending_search.clone();
        let (player_f, played_scope_f) = (player.clone(), played_scope.clone());
        ui.on_table_filter_changed(move |s| {
            *pending.borrow_mut() = Some(s.to_string());
            let mut st = st.borrow_mut();
            st.filter = s.to_string();
            rebuild_table(&mut st, &model);
            follow_table(&st, &played_scope_f, &player_f);
        });
    }
    {
        let (st, player_t, queue_model_t) = (
            table_state.clone(),
            player.clone(),
            queue_model.clone(),
        );
        let played_scope_t = played_scope.clone();
        let weak = ui.as_weak();
        ui.on_table_activated(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let tracks = st.borrow().tracks.clone();
            let index = index as usize;
            if index >= tracks.len() {
                return;
            }
            // Remember which list this came from — clicking the name returns here.
            *played_scope_t.borrow_mut() = st.borrow().scope.clone();
            // The table's visible order — filtered, sorted — becomes the context.
            if let Some(p) = player_t.borrow_mut().as_mut() {
                p.set_tracks(tracks.clone());
                if let Err(e) = p.play_index(index) {
                    show_play_error(&ui, &e);
                    return;
                }
                push_now_playing(&ui, p);
                refresh_queue(p, &queue_model_t);
            }
        });
    }

    {
        let (db_t, st, model) = (db.clone(), table_state.clone(), table_model.clone());
        let (player_r, played_scope_r) = (player.clone(), played_scope.clone());
        let weak = ui.as_weak();
        ui.on_table_rated(move |index, stars| {
            let Some(ui) = weak.upgrade() else { return };
            let mut st = st.borrow_mut();
            let Some(track) = st.tracks.get(index as usize) else { return };
            // Clicking the star it already has clears it — the second tap on a
            // toggle, not a way to be stuck at one star forever. In single-star
            // mode the whole cell is one toggle between nothing and five.
            let new = if st.star_mode == 1 {
                if track.rating > 0 { 0 } else { 5 }
            } else if track.rating == stars {
                0
            } else {
                stars
            };
            let (id, path) = (track.id.clone(), track.path.clone());
            if let Err(e) = db_t.set_track_rating(&id, new) {
                eprintln!("no se pudo guardar la puntuación: {e}");
                return;
            }
            // The disk half, through the helper — the same priority order the
            // desktop honours, read from the same setting. Off this thread:
            // writing a tag can mean rewriting the file.
            let order = db_t
                .get_setting("rating_source_priority")
                .ok()
                .flatten();
            // Remote tracks keep their rating in the database only (v1).
            if !netui::is_remote(&path) {
                let path = path.clone();
                std::thread::spawn(move || {
                    if let Err(e) = tunante_helper::rate(
                        std::path::Path::new(&path),
                        new,
                        order.as_deref(),
                        std::time::Duration::from_secs(20),
                    ) {
                        eprintln!("no se pudo escribir la puntuación en disco: {e}");
                    }
                });
            }
            for t in st.all.iter_mut().filter(|t| t.path == path) {
                t.rating = new;
            }
            rebuild_table(&mut st, &model);
            // Sorted by stars, a rating moves the row — and the queue with it.
            follow_table(&st, &played_scope_r, &player_r);
            // The transport's stars follow when the rated row is the one
            // playing, and Favoritos' number moves either way.
            if ui.get_now_path() == path.as_str() {
                ui.set_now_rating(new);
                ui.set_now_stars(SharedString::from(stars_for_mode(new, st.star_mode)));
            }
            refresh_counts(&db_t, &ui);
        });
    }
    {
        let (st, player_t) = (table_state.clone(), player.clone());
        ui.on_table_enqueued(move |index| {
            let batch = {
                let st = st.borrow();
                let i = index as usize;
                if st.selected.len() > 1 && st.selected.contains(&i) {
                    // The visible order, not click order: "and then these".
                    let mut idx: Vec<usize> = st.selected.iter().copied().collect();
                    idx.sort_unstable();
                    idx.iter().filter_map(|&j| st.tracks.get(j).cloned()).collect()
                } else {
                    st.tracks.get(i).cloned().into_iter().collect::<Vec<_>>()
                }
            };
            if batch.is_empty() {
                return;
            }
            if let Some(p) = player_t.borrow_mut().as_mut() {
                p.enqueue_many(batch);
            }
        });
    }
    {
        let (st, player_t, queue_model_t) = (
            table_state.clone(),
            player.clone(),
            queue_model.clone(),
        );
        ui.on_table_play_next(move |index| {
            let batch = {
                let st = st.borrow();
                let i = index as usize;
                if st.selected.len() > 1 && st.selected.contains(&i) {
                    let mut idx: Vec<usize> = st.selected.iter().copied().collect();
                    idx.sort_unstable();
                    idx.iter().filter_map(|&j| st.tracks.get(j).cloned()).collect()
                } else {
                    st.tracks.get(i).cloned().into_iter().collect::<Vec<_>>()
                }
            };
            if batch.is_empty() {
                return;
            }
            if let Some(p) = player_t.borrow_mut().as_mut() {
                p.play_next(batch);
                refresh_queue(p, &queue_model_t);
            }
        });
    }
    {
        let (st, player_m) = (table_state.clone(), player.clone());
        let queue_model_m = queue_model.clone();
        ui.on_table_row_middle_clicked(move |index| {
            let track = {
                let st = st.borrow();
                st.tracks.get(index as usize).cloned()
            };
            let Some(track) = track else { return };
            if let Some(p) = player_m.borrow_mut().as_mut() {
                // Toggle: already waiting in the user queue → out; not
                // there → in. The old desktop's middle-click.
                let pos = p.user_queue().iter().position(|t| t.path == track.path);
                match pos {
                    Some(i) => {
                        let _ = p.dequeue_user(i);
                    }
                    None => p.play_next(vec![track]),
                }
                refresh_queue(p, &queue_model_m);
            }
        });
    }
    /// A position in `len`, picked from the clock. Not a general-purpose
    /// random: for "surprise me" out of a collection, the sub-second part of
    /// the current time is as unpredictable as a click can be, and it costs no
    /// dependency.
    fn random_index(len: usize) -> usize {
        if len <= 1 {
            return 0;
        }
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos() as usize)
            .unwrap_or(0)
            % len
    }

    // Double-click on a sidebar collection plays it — random start when
    // shuffle is on, like the old desktop.
    fn play_collection(
        ui: &AppWindow,
        player: &Rc<RefCell<Option<player::Player>>>,
        queue_model: &VecModel<QueueRow>,
        tracks: Vec<tunante_core::db::models::Track>,
    ) {
        if tracks.is_empty() {
            return;
        }
        if let Some(p) = player.borrow_mut().as_mut() {
            let start = if p.shuffle() { random_index(tracks.len()) } else { 0 };
            p.set_tracks(tracks.clone());
            match p.play_index(start) {
                Ok(()) => push_now_playing(ui, p),
                Err(e) => show_play_error(ui, &e),
            }
            refresh_queue(p, queue_model);
        }
    }
    {
        let (db_p, st, player_p) = (db.clone(), table_state.clone(), player.clone());
        let (queue_model_p, played_scope_p) = (queue_model.clone(), played_scope.clone());
        let weak = ui.as_weak();
        ui.on_sidebar_play_all(move || {
            let Some(ui) = weak.upgrade() else { return };
            let tracks = {
                let mut st = st.borrow_mut();
                if !st.built {
                    st.built = true;
                    st.all = db_p.get_all_tracks().unwrap_or_default();
                }
                *played_scope_p.borrow_mut() = st.scope.clone();
                if st.tracks.is_empty() { st.all.clone() } else { st.tracks.clone() }
            };
            play_collection(&ui, &player_p, &queue_model_p, tracks);
        });
    }
    {
        let (db_p, player_p, queue_model_p) = (db.clone(), player.clone(), queue_model.clone());
        let played_scope_p = played_scope.clone();
        let weak = ui.as_weak();
        ui.on_playlist_played(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            let tracks = db_p.get_playlist_tracks(&id).unwrap_or_default();
            *played_scope_p.borrow_mut() = Scope::Playlist {
                ids: tracks.iter().map(|t| t.id.clone()).collect(),
                id: id.to_string(),
            };
            play_collection(&ui, &player_p, &queue_model_p, tracks);
        });
    }
    {
        let (db_p, player_p, queue_model_p) = (db.clone(), player.clone(), queue_model.clone());
        let played_scope_p = played_scope.clone();
        let weak = ui.as_weak();
        ui.on_folder_played(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            let folder = sidebar_folder_path(&db_p, &id);
            let Some(folder) = folder else { return };
            let tracks: Vec<_> = db_p
                .get_all_tracks()
                .unwrap_or_default()
                .into_iter()
                .filter(|t| {
                    let (real, _) = tunante_core::vgm_path::parse_vgm_path(&t.path);
                    real.strip_prefix(folder.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
                })
                .collect();
            *played_scope_p.borrow_mut() = Scope::Folder(folder);
            play_collection(&ui, &player_p, &queue_model_p, tracks);
        });
    }
    // The row menu's "see everything of…" group. The four labels are filled
    // just before the popup opens rather than carried on every row: one set of
    // strings for the whole table instead of four more on each of thirty
    // thousand. Slint calls this synchronously from the same handler that shows
    // the menu, so the entries are already worded by the time it draws.
    {
        let st = table_state.clone();
        let weak = ui.as_weak();
        ui.on_table_row_menu_opened(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let st = st.borrow();
            let track = st.tracks.get(index as usize);
            let label = |kind: &str| {
                SharedString::from(track.map(|t| row_scope_label(t, kind)).unwrap_or_default())
            };
            ui.set_table_menu_game(label("game"));
            ui.set_table_menu_artist(label("artist"));
            ui.set_table_menu_console(label("console"));
            ui.set_table_menu_album(label("album"));
            let i = index as usize;
            ui.set_table_menu_count(if st.selected.len() > 1 && st.selected.contains(&i) {
                st.selected.len() as i32
            } else {
                1
            });
        });
    }
    {
        let (db_s, st, model) = (db.clone(), table_state.clone(), table_model.clone());
        let weak = ui.as_weak();
        ui.on_table_scope_from_row(move |index, kind| {
            let Some(ui) = weak.upgrade() else { return };
            let scope = {
                let st = st.borrow();
                st.tracks
                    .get(index as usize)
                    .and_then(|t| row_scope(t, &kind))
                    .map(|(_, scope)| scope)
            };
            let Some(scope) = scope else { return };
            open_scope_in_table(&ui, &db_s, &st, &model, scope);
        });
    }
    {
        let st = table_state.clone();
        ui.on_table_open_folder(move |index| {
            let path = {
                let st = st.borrow();
                st.tracks.get(index as usize).map(|t| t.path.clone())
            };
            let Some(path) = path else { return };
            let (real, _) = tunante_core::vgm_path::parse_vgm_path(&path);
            // The mirror is the cache's private tree, not the user's files.
            if netui::is_remote(real) {
                return;
            }
            // FileManager1 selects the file itself; the xdg-open fallback
            // inside only opens the folder when nobody answers the bus.
            integrate::reveal(std::path::Path::new(real));
        });
    }
    // --- Convert to MP3 ------------------------------------------------------
    //
    // Right-click → "Convertir a MP3…" → the system's save dialog → a sheet
    // with a bar and Cancelar, then "Mostrar en la carpeta" and Cerrar. The
    // encoding is `tunante-decoder export`'s (tunante_helper::export), on a
    // worker thread; this 100 ms timer runs only while a job exists and drains
    // its channels, the same shape as every other worker here.
    {
        let job: Rc<RefCell<Option<ConvertJob>>> = Rc::new(RefCell::new(None));
        let tick = Rc::new(slint::Timer::default());
        let db_c = db.clone();
        {
            let (st, player_c, job, tick) = (table_state.clone(), player.clone(), job.clone(), tick.clone());
            let db_c = db_c.clone();
            let net_c = net.clone();
            let weak = ui.as_weak();
            ui.on_table_convert(move |index| {
                if job.borrow().is_some() {
                    return; // one at a time; the sheet is already up
                }
                // The selection when the clicked row is in it, in the order it
                // is drawn — the same rule as Encolar — else that row alone.
                let tracks: Vec<_> = {
                    let st = st.borrow();
                    let i = index as usize;
                    if st.selected.len() > 1 && st.selected.contains(&i) {
                        let mut idx: Vec<usize> = st.selected.iter().copied().collect();
                        idx.sort_unstable();
                        idx.iter().filter_map(|&j| st.tracks.get(j).cloned()).collect()
                    } else {
                        st.tracks.get(i).cloned().into_iter().collect()
                    }
                };
                if tracks.is_empty() {
                    return;
                }
                // The player's own loop count, fade and vgmstream loops: each
                // file lasts exactly what the track lasts in the app.
                let (loops, fade_ms, vgm_loop_count) = player_c
                    .borrow_mut()
                    .as_mut()
                    .map(|p| p.engine_mut().loop_settings())
                    .unwrap_or((2, 8_000, None));
                let requests: Vec<_> = tracks
                    .iter()
                    .map(|t| export_request(t, loops, fade_ms, vgm_loop_count))
                    .collect();

                let folder = db_c
                    .get_setting("convert_last_dir")
                    .ok()
                    .flatten()
                    .map(std::path::PathBuf::from)
                    .filter(|d| d.is_dir());
                let (tx, rx) = std::sync::mpsc::channel();
                if requests.len() == 1 {
                    filedialog::save_as(
                        tunante_core::i18n::tr("Convertir a MP3"),
                        format!("{}.mp3", safe_file_name(&requests[0].title)),
                        folder,
                        filedialog::SaveKind::Mp3,
                        tx,
                    );
                } else {
                    // Several go into a folder of their own, which the user
                    // names and places: the album they share, if they share one.
                    filedialog::save_as(
                        tunante_core::i18n::tr("Carpeta para las pistas en MP3"),
                        safe_file_name(&batch_folder_name(&requests)),
                        folder,
                        filedialog::SaveKind::NewFolder,
                        tx,
                    );
                }
                *job.borrow_mut() = Some(ConvertJob {
                    requests,
                    target: std::path::PathBuf::new(),
                    saving: Some(rx),
                    events: None,
                    cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    current: 0,
                    failures: Vec::new(),
                    net: net_c.clone(),
                });
                let (job, db_c, weak) = (job.clone(), db_c.clone(), weak.clone());
                let tick_w = Rc::downgrade(&tick);
                tick.start(slint::TimerMode::Repeated, std::time::Duration::from_millis(100), move || {
                    let Some(ui) = weak.upgrade() else { return };
                    if !drain_convert(&ui, &job, &db_c) {
                        if let Some(t) = tick_w.upgrade() {
                            t.stop();
                        }
                    }
                });
            });
        }
        {
            let job = job.clone();
            let weak = ui.as_weak();
            ui.on_convert_cancel(move || {
                if let Some(j) = job.borrow().as_ref() {
                    j.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                // The sheet goes now; the worker deletes the half file and its
                // "cancelled" ends the job on the next tick.
                if let Some(ui) = weak.upgrade() {
                    ui.set_converting(false);
                }
            });
        }
        {
            let (job, tick) = (job.clone(), tick.clone());
            let weak = ui.as_weak();
            ui.on_convert_close(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_converting(false);
                }
                *job.borrow_mut() = None;
                tick.stop();
            });
        }
        {
            let job = job.clone();
            ui.on_convert_reveal(move || {
                if let Some(j) = job.borrow().as_ref() {
                    integrate::reveal(&j.target);
                }
            });
        }
    }

    // The one channel every art/metadata worker reports through; the timer
    // drains it. Created here because reclassification's suggestions worker
    // is the earliest sender.
    let (cover_tx, cover_rx) = std::sync::mpsc::channel::<CoverMsg>();

    // --- Reclassification --------------------------------------------------
    //
    // The catalog, "(automática)" first: an empty id means "let the rules
    // decide", which set_override turns into clearing the correction.
    {
        ui.set_consoles(ModelRc::new(VecModel::from(consoles_for_filter(""))));
    }
    {
        let weak = ui.as_weak();
        ui.on_reclass_console_filter_changed(move |q| {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_consoles(ModelRc::new(VecModel::from(consoles_for_filter(&q))));
        });
    }
    let sugg_model = Rc::new(VecModel::from(Vec::<SharedString>::new()));
    ui.set_reclass_suggestions(ModelRc::from(sugg_model.clone()));
    // What Guardar will correct, captured when the sheet opens so a re-sorted
    // table cannot change what it means: every folder the rows sit in, and
    // every row. One row gives one of each; a multi-selection that includes
    // the clicked row gives the whole selection, which is how two games in
    // two folders get their console in one go instead of one folder at a time.
    struct ReclassTarget {
        folders: Vec<String>,
        tracks: Vec<String>,
    }
    let reclass_target: Rc<RefCell<Option<ReclassTarget>>> = Rc::new(RefCell::new(None));

    {
        let (st, target, sugg) = (
            table_state.clone(),
            reclass_target.clone(),
            sugg_model.clone(),
        );
        let weak = ui.as_weak();
        ui.on_table_reclassify_requested(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let st = st.borrow();
            let i = index as usize;
            // The row, or the selection it is part of — the same rule the
            // playlist picker and the rating follow.
            let picked: Vec<&tunante_core::db::models::Track> =
                if st.selected.len() > 1 && st.selected.contains(&i) {
                    let mut idx: Vec<usize> = st.selected.iter().copied().collect();
                    idx.sort_unstable();
                    idx.iter().filter_map(|&j| st.tracks.get(j)).collect()
                } else {
                    let Some(t) = st.tracks.get(i) else { return };
                    vec![t]
                };
            let Some(first) = picked.first() else { return };
            // The game's folder, not the disc's: five discs are one folder
            // here, so "Toda la carpeta" on any of them corrects the rip.
            let mut folders: Vec<String> = Vec::new();
            for t in &picked {
                let folder = tunante_core::classify::correction_folder_of(&t.path);
                if !folders.contains(&folder) {
                    folders.push(folder);
                }
            }
            let folder_name = |f: &str| {
                std::path::Path::new(f)
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| f.to_string())
            };
            let heading = if picked.len() == 1 {
                folder_name(&folders[0])
            } else if folders.len() == 1 {
                tunante_core::i18n::tr("{} pistas de «{}»")
                    .replacen("{}", &picked.len().to_string(), 1)
                    .replacen("{}", &folder_name(&folders[0]), 1)
            } else {
                tunante_core::i18n::tr("{} pistas en {} carpetas")
                    .replacen("{}", &picked.len().to_string(), 1)
                    .replacen("{}", &folders.len().to_string(), 1)
            };
            // Prefill only what the whole selection agrees on. Two games
            // selected together must not open with one game's name filled
            // in, or Guardar would rename the other.
            let common = |get: fn(&tunante_core::db::models::Track) -> &str| -> String {
                let v = get(first);
                if picked.iter().all(|t| get(t) == v) { v.to_string() } else { String::new() }
            };
            let console = common(|t| t.console_id.as_str());
            let game = common(|t| t.game.as_str());
            ui.set_reclass_selection_count(picked.len() as i32);
            ui.set_reclass_selection_folders(folders.len() as i32);
            *target.borrow_mut() = Some(ReclassTarget {
                folders,
                tracks: picked.iter().map(|t| t.path.clone()).collect(),
            });
            ui.set_reclass_heading(SharedString::from(heading));
            ui.set_reclass_scope_folder(true);
            ui.set_reclass_console_filter(SharedString::new());
            ui.set_consoles(ModelRc::new(VecModel::from(consoles_for_filter(""))));
            ui.set_reclass_console(SharedString::from(console));
            ui.set_reclass_game(SharedString::from(game));
            sugg.set_vec(Vec::new());
            ui.set_reclassifying(true);
        });
    }
    let reclass_gen = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    {
        let (st, sugg, tx, gen) = (
            table_state.clone(),
            sugg_model.clone(),
            cover_tx.clone(),
            reclass_gen.clone(),
        );
        let weak = ui.as_weak();
        ui.on_reclass_game_edited(move |raw| {
            let Some(ui) = weak.upgrade() else { return };
            // The library answers instantly, so a correction lands on the
            // spelling the collection uses; the archive and Steam answer over
            // the channel, generation-stamped so typing outruns them safely.
            let q = library::plegar(&raw);
            let mut out: Vec<SharedString> = Vec::new();
            let mut seen = std::collections::HashSet::new();
            let mut library_names: Vec<String> = Vec::new();
            if q.len() >= 2 {
                for t in st.borrow().all.iter() {
                    if t.game.is_empty() {
                        continue;
                    }
                    if seen.insert(t.game.to_lowercase()) {
                        library_names.push(t.game.clone());
                        if library::plegar(&t.game).contains(&q) && out.len() < 8 {
                            out.push(SharedString::from(t.game.as_str()));
                        }
                    }
                }
            }
            sugg.set_vec(out);
            if q.len() >= 2 {
                let generation =
                    gen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                spawn_reclass_suggest(
                    tx.clone(),
                    generation,
                    ui.get_reclass_console().to_string(),
                    raw.to_string(),
                    library_names,
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_reclass_cancelled(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_reclassifying(false);
            }
        });
    }
    {
        let (db_r, st, model, target) = (
            db.clone(),
            table_state.clone(),
            table_model.clone(),
            reclass_target.clone(),
        );
        let (tree_r, views_r) = (tree.clone(), views.clone());
        let weak = ui.as_weak();
        ui.on_reclass_accepted(move || {
            let Some(ui) = weak.upgrade() else { return };
            let Some(target) = target.borrow_mut().take() else {
                ui.set_reclassifying(false);
                return;
            };
            let (scope, paths) = if ui.get_reclass_scope_folder() {
                ("folder", target.folders)
            } else {
                ("track", target.tracks)
            };
            let console = ui.get_reclass_console().to_string();
            let game = ui.get_reclass_game().to_string();

            // set_override re-derives every affected row itself, and an
            // all-empty correction becomes a clear — core's rules, reused.
            for path in &paths {
                if let Err(e) = db_r.set_override(
                    &uuid::Uuid::new_v4().to_string(),
                    scope,
                    path,
                    Some(&console),
                    Some(&game),
                ) {
                    eprintln!("no se pudo guardar la corrección: {e}");
                    ui.set_reclassifying(false);
                    return;
                }
            }

            // Derived columns changed under the caches: re-read, re-cut.
            {
                let mut st = st.borrow_mut();
                st.all = db_r.get_all_tracks().unwrap_or_default();
                rebuild_table(&mut st, &model);
            }
            refresh_library(&ui, &tree_r, &db_r, &views_r);
            ui.set_reclassifying(false);
        });
    }

    // --- The cover picker ----------------------------------------------------
    //
    // Network on worker threads, results through a channel the timer drains —
    // the same shape as the scanner. Slint cannot show a URL, so the worker
    // downloads the thumbnails too; the UI thread only decodes.
    let cover_target: Rc<RefCell<Option<tunante_core::db::models::Track>>> =
        Rc::new(RefCell::new(None));
    let cover_urls: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    // Bumped on every new cover search; results carry the value and the
    // drain drops any that are not the latest.
    let cover_gen: Rc<std::cell::Cell<u64>> = Rc::new(std::cell::Cell::new(0));
    let cover_model = Rc::new(VecModel::from(Vec::<CoverCandidate>::new()));
    ui.set_cover_candidates(ModelRc::from(cover_model.clone()));

    {
        let (st, target, tx) = (table_state.clone(), cover_target.clone(), cover_tx.clone());
        let (urls, model) = (cover_urls.clone(), cover_model.clone());
        let cover_gen = cover_gen.clone();
        let weak = ui.as_weak();
        ui.on_table_cover_requested(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let t = st.borrow().tracks.get(index as usize).cloned();
            let Some(t) = t else { return };
            ui.set_cover_heading(SharedString::from(if t.game.is_empty() {
                t.album.clone()
            } else {
                t.game.clone()
            }));
            ui.set_cover_query(SharedString::new());
            ui.set_cover_status(SharedString::from(tunante_core::i18n::tr("Buscando…")));
            urls.borrow_mut().clear();
            model.set_vec(Vec::new());
            *target.borrow_mut() = Some(t.clone());
            ui.set_covering(true);
            let g = cover_gen.get() + 1;
            cover_gen.set(g);
            spawn_cover_search(tx.clone(), t, None, g);
        });
    }
    {
        let (target, tx) = (cover_target.clone(), cover_tx.clone());
        let cover_gen = cover_gen.clone();
        let weak = ui.as_weak();
        ui.on_cover_search(move |q| {
            let Some(ui) = weak.upgrade() else { return };
            let Some(t) = target.borrow().clone() else { return };
            ui.set_cover_status(SharedString::from(tunante_core::i18n::tr("Buscando…")));
            let q = q.trim().to_string();
            let g = cover_gen.get() + 1;
            cover_gen.set(g);
            spawn_cover_search(tx.clone(), t, (!q.is_empty()).then_some(q), g);
        });
    }
    {
        let (target, dirty) = (cover_target.clone(), std::sync::Arc::clone(&art_dirty));
        let (db_c, tx) = (db.clone(), cover_tx.clone());
        let weak = ui.as_weak();
        ui.on_cover_auto(move || {
            let Some(ui) = weak.upgrade() else { return };
            let Some(t) = target.borrow().clone() else { return };
            ui.set_cover_status(SharedString::from(tunante_core::i18n::tr("Descargando la mejor…")));
            let store = db_c
                .get_setting("store_covers_in_folder")
                .ok()
                .flatten()
                .map(|v| v == "true")
                .unwrap_or(false);
            let (tx, dirty) = (tx.clone(), std::sync::Arc::clone(&dirty));
            std::thread::spawn(move || {
                // The old refetch_cover: forget what the cache thinks, take
                // the archive's best answer, apply it over what exists.
                let req = cover_request_for(&t, store);
                let resolver = cover_resolver();
                resolver.forget(&req);
                let opts = tunante_art::resolver::BulkOptions {
                    min_confidence: tunante_art::Confidence::High,
                    overwrite: tunante_art::folder::Overwrite::Replace,
                    ..Default::default()
                };
                let plans = resolver.resolve_many(vec![req], &opts, |_| {});
                let ok = plans
                    .first()
                    .is_some_and(|p| p.written.is_some() || p.existing.is_some());
                dirty.store(true, std::sync::atomic::Ordering::Relaxed);
                let _ = tx.send(CoverMsg::Status(
                    if ok {
                        tunante_core::i18n::tr("Aplicada la mejor del archivo.")
                    } else {
                        tunante_core::i18n::tr("Nada con confianza suficiente; elige a mano.")
                    },
                ));
            });
        });
    }
    {
        let (target, urls, tx) = (cover_target.clone(), cover_urls.clone(), cover_tx.clone());
        let weak = ui.as_weak();
        ui.on_cover_chosen(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let Some(t) = target.borrow().clone() else { return };
            let Some(url) = urls.borrow().get(index as usize).cloned() else {
                return;
            };
            ui.set_cover_status(SharedString::from("Descargando…"));
            let tx = tx.clone();
            std::thread::spawn(move || {
                // With the folder as destination: choosing is the user
                // deciding, so this write replaces — same rules as the
                // desktop's choose_cover.
                let req = cover_request_for(&t, true);
                match cover_resolver().fetch_chosen(&req, &url) {
                    Ok(_) => {
                        let _ = tx.send(CoverMsg::Saved);
                    }
                    Err(e) => {
                        let _ = tx.send(CoverMsg::Status(format!("{}: {e}", tunante_core::i18n::tr("No se pudo guardar"))));
                    }
                }
            });
        });
    }

    // --- Track names from the archive ----------------------------------------
    let names_pending: Rc<RefCell<Option<(String, Vec<String>, Vec<String>)>>> =
        Rc::new(RefCell::new(None));
    let names_rows_model = Rc::new(VecModel::from(Vec::<SharedString>::new()));
    ui.set_names_rows(ModelRc::from(names_rows_model.clone()));
    let names_file: Rc<RefCell<String>> = Rc::new(RefCell::new(String::new()));
    {
        let (st, tx) = (table_state.clone(), cover_tx.clone());
        let (rows, file_cell) = (names_rows_model.clone(), names_file.clone());
        let weak = ui.as_weak();
        ui.on_table_names_requested(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let st = st.borrow();
            let Some(t) = st.tracks.get(index as usize) else { return };
            let (real, _) = tunante_core::vgm_path::parse_vgm_path(&t.path);
            let file = real.to_string();
            let subsongs = st
                .all
                .iter()
                .filter(|x| tunante_core::vgm_path::parse_vgm_path(&x.path).0 == file)
                .count();

            *file_cell.borrow_mut() = file.clone();
            rows.set_vec(Vec::new());
            ui.set_names_can_apply(false);
            ui.set_names_heading(SharedString::from(if t.game.is_empty() {
                std::path::Path::new(&file)
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default()
            } else {
                t.game.clone()
            }));
            ui.set_naming(true);

            let system = tunante_core::console::by_id(&t.console_id).and_then(|c| c.zophar);
            let Some(system) = system else {
                ui.set_names_status(SharedString::from(tunante_core::i18n::tr(
                    "El formato de esta consola lleva una canción por fichero: \
                     no hay listado que consultar.",
                )));
                return;
            };
            if t.game.trim().is_empty() {
                ui.set_names_status(SharedString::from(tunante_core::i18n::tr(
                    "Ponle nombre al juego primero — el listado se busca por él.",
                )));
                return;
            }
            if subsongs <= 1 {
                ui.set_names_status(SharedString::from(tunante_core::i18n::tr(
                    "Este fichero lleva una sola canción.",
                )));
                return;
            }
            ui.set_names_status(SharedString::from(tunante_core::i18n::tr("Consultando el archivo…")));
            spawn_names_fetch(tx.clone(), system, t.game.clone(), subsongs);
        });
    }
    {
        let (pending, tx, file_cell) =
            (names_pending.clone(), cover_tx.clone(), names_file.clone());
        let (db_file,) = (dbfile.clone(),);
        let weak = ui.as_weak();
        ui.on_names_apply(move || {
            let Some(ui) = weak.upgrade() else { return };
            let Some((_, titles, lengths)) = pending.borrow_mut().take() else {
                return;
            };
            ui.set_names_can_apply(false);
            ui.set_names_status(SharedString::from(tunante_core::i18n::tr("Escribiendo…")));
            // "Fix the lengths too" off: keep whatever is already timed, so
            // the .m3u carries only the titles the user came for.
            let lengths = if ui.get_names_fix_lengths() {
                lengths
            } else {
                Vec::new()
            };
            spawn_names_apply(
                tx.clone(),
                db_file.clone(),
                file_cell.borrow().clone(),
                titles,
                lengths,
            );
        });
    }

    // --- Add to playlist from the table --------------------------------------
    let add_targets: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    {
        let (st, targets) = (table_state.clone(), add_targets.clone());
        let weak = ui.as_weak();
        ui.on_table_add_to_playlist(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let st = st.borrow();
            let i = index as usize;
            let (ids, heading) = if st.selected.len() > 1 && st.selected.contains(&i) {
                let mut idx: Vec<usize> = st.selected.iter().copied().collect();
                idx.sort_unstable();
                let ids: Vec<String> =
                    idx.iter().filter_map(|&j| st.tracks.get(j).map(|t| t.id.clone())).collect();
                let heading =
                    tunante_core::i18n::tr("Añadir {} pistas a…").replace("{}", &ids.len().to_string());
                (ids, heading)
            } else {
                let Some(t) = st.tracks.get(i) else { return };
                let name = if t.title.is_empty() { t.path.clone() } else { t.title.clone() };
                (vec![t.id.clone()], tunante_core::i18n::tr("Añadir «{}» a…").replace("{}", &name))
            };
            if ids.is_empty() {
                return;
            }
            *targets.borrow_mut() = ids;
            ui.set_pick_heading(SharedString::from(heading));
            ui.set_picking_playlist(true);
        });
    }
    {
        let (db_p, targets, views_p) = (db.clone(), add_targets.clone(), views.clone());
        let weak = ui.as_weak();
        ui.on_playlist_picked(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            let ids = std::mem::take(&mut *targets.borrow_mut());
            if !ids.is_empty() {
                if let Err(e) = db_p.add_tracks_to_playlist(&id, &ids) {
                    eprintln!("no se pudo añadir a la lista: {e}");
                }
                refresh_playlists(&db_p, &views_p, "");
            }
            ui.set_picking_playlist(false);
        });
    }
    {
        let (db_p, targets, views_p) = (db.clone(), add_targets.clone(), views.clone());
        let weak = ui.as_weak();
        ui.on_playlist_created_for_add(move |name| {
            let Some(ui) = weak.upgrade() else { return };
            let ids = std::mem::take(&mut *targets.borrow_mut());
            let id = uuid::Uuid::new_v4().to_string();
            if let Err(e) = db_p.create_playlist(&id, &name) {
                eprintln!("no se pudo crear la lista: {e}");
            } else if !ids.is_empty() {
                if let Err(e) = db_p.add_tracks_to_playlist(&id, &ids) {
                    eprintln!("no se pudo añadir a la lista: {e}");
                }
            }
            refresh_playlists(&db_p, &views_p, "");
            ui.set_picking_playlist(false);
        });
    }

    // --- Selection and keyboard in the table --------------------------------
    {
        let (st, model) = (table_state.clone(), table_model.clone());
        let weak = ui.as_weak();
        ui.on_table_row_clicked(move |i, ctrl, shift| {
            let Some(ui) = weak.upgrade() else { return };
            let i = i as usize;
            let mut st = st.borrow_mut();
            if i >= st.tracks.len() {
                return;
            }
            if shift && ctrl {
                // The range JOINS the selection instead of replacing it —
                // the old desktop's Ctrl+Shift.
                let (a, b) = (st.anchor.min(i), st.anchor.max(i));
                st.selected.extend(a..=b);
            } else if shift {
                let (a, b) = (st.anchor.min(i), st.anchor.max(i));
                st.selected = (a..=b).collect();
            } else if ctrl {
                if !st.selected.insert(i) {
                    st.selected.remove(&i);
                }
                st.anchor = i;
            } else {
                st.selected = std::iter::once(i).collect();
                st.anchor = i;
            }
            repaint_selection(&st, &model);
            ui.set_table_cursor(i as i32);
        });
    }
    {
        let (st, model) = (table_state.clone(), table_model.clone());
        let weak = ui.as_weak();
        ui.on_table_cursor_moved(move |delta, shift| {
            let Some(ui) = weak.upgrade() else { return };
            let mut st = st.borrow_mut();
            if st.tracks.is_empty() {
                return;
            }
            let last = st.tracks.len() as i32 - 1;
            let cur = ui.get_table_cursor();
            let next = if cur < 0 {
                if delta > 0 { 0 } else { last }
            } else {
                (cur + delta).clamp(0, last)
            } as usize;
            if shift {
                let (a, b) = (st.anchor.min(next), st.anchor.max(next));
                st.selected = (a..=b).collect();
            } else {
                st.selected = std::iter::once(next).collect();
                st.anchor = next;
            }
            repaint_selection(&st, &model);
            ui.set_table_cursor(next as i32);
        });
    }
    {
        let (st, model) = (table_state.clone(), table_model.clone());
        ui.on_table_select_all(move || {
            let mut st = st.borrow_mut();
            st.selected = (0..st.tracks.len()).collect();
            repaint_selection(&st, &model);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_table_activate_cursor(move || {
            let Some(ui) = weak.upgrade() else { return };
            let cursor = ui.get_table_cursor();
            if cursor >= 0 {
                ui.invoke_table_activated(cursor);
            }
        });
    }

    // --- The metadata editor ---------------------------------------------
    // Which tracks the open sheet is about. Ids and not row indices: the
    // table can be re-sorted or re-filtered underneath a dialog. One id is
    // the single editor, several is the batch one.
    let edit_target: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    {
        let (st, target) = (table_state.clone(), edit_target.clone());
        let weak = ui.as_weak();
        ui.on_table_edit_requested(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let st = st.borrow();
            let i = index as usize;
            let Some(t) = st.tracks.get(i) else { return };

            if st.selected.len() > 1 && st.selected.contains(&i) {
                // The batch editor: per-track fields hide, an empty field
                // leaves that column alone on every selected track.
                let mut idx: Vec<usize> = st.selected.iter().copied().collect();
                idx.sort_unstable();
                let picked: Vec<&tunante_core::db::models::Track> =
                    idx.iter().filter_map(|&j| st.tracks.get(j)).collect();
                *target.borrow_mut() = picked.iter().map(|t| t.id.clone()).collect();

                let uniform = |get: fn(&tunante_core::db::models::Track) -> &str| {
                    let first = get(picked[0]);
                    picked.iter().all(|t| get(t) == first).then(|| first.to_string())
                };
                ui.set_meta_batch(true);
                ui.set_meta_heading(SharedString::from(
                    tunante_core::i18n::tr("{} pistas seleccionadas").replace("{}", &picked.len().to_string()),
                ));
                ui.set_meta_detail(SharedString::from(tunante_core::i18n::tr(
                    "Un campo vacío no toca nada.",
                )));
                ui.set_meta_title(SharedString::new());
                ui.set_meta_artist(SharedString::from(
                    uniform(|t| t.artist.as_str()).unwrap_or_default(),
                ));
                ui.set_meta_album(SharedString::from(
                    uniform(|t| t.album.as_str()).unwrap_or_default(),
                ));
                ui.set_meta_track(SharedString::new());
                ui.set_meta_tech(SharedString::new());
                ui.set_editing_metadata(true);
                return;
            }

            *target.borrow_mut() = vec![t.id.clone()];
            let name = std::path::Path::new(
                tunante_core::vgm_path::parse_vgm_path(&t.path).0,
            )
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
            ui.set_meta_batch(false);
            ui.set_meta_heading(SharedString::from(name));
            ui.set_meta_detail(SharedString::from(format!(
                "{} · {}",
                table_console_label(t),
                t.path
            )));
            ui.set_meta_title(SharedString::from(t.title.as_str()));
            ui.set_meta_artist(SharedString::from(t.artist.as_str()));
            ui.set_meta_album(SharedString::from(t.album.as_str()));
            ui.set_meta_track(SharedString::from(
                t.track_number.map(|n| n.to_string()).unwrap_or_default(),
            ));
            // The read-only half of the old Properties dialog, one line.
            let mut tech: Vec<String> = vec![
                cell_for(t, "duration", false, 0),
                t.codec.to_uppercase(),
            ];
            for extra in [
                cell_for(t, "samplerate", false, 0),
                cell_for(t, "channels", false, 0),
                cell_for(t, "bitrate", false, 0),
                cell_for(t, "size", false, 0),
            ] {
                if !extra.is_empty() {
                    tech.push(extra);
                }
            }
            if t.rating > 0 {
                tech.push(stars_for(t.rating));
            }
            ui.set_meta_tech(SharedString::from(tech.join(" · ")));
            ui.set_editing_metadata(true);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_metadata_cancelled(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_editing_metadata(false);
            }
        });
    }
    {
        let (db_m, st, model, target) = (
            db.clone(),
            table_state.clone(),
            table_model.clone(),
            edit_target.clone(),
        );
        let (tree_m, views_m) = (tree.clone(), views.clone());
        let weak = ui.as_weak();
        ui.on_metadata_accepted(move || {
            let Some(ui) = weak.upgrade() else { return };
            let ids = std::mem::take(&mut *target.borrow_mut());
            if ids.is_empty() {
                ui.set_editing_metadata(false);
                return;
            }
            let batch = ids.len() > 1;
            let title = ui.get_meta_title().to_string();
            let artist = ui.get_meta_artist().to_string();
            let album = ui.get_meta_album().to_string();
            let track_raw = ui.get_meta_track().to_string();
            // Single editor: empty clears the number, unparseable leaves it.
            // Batch: numbers are per-track and never touched.
            let track_number = if batch || !track_raw.trim().is_empty() {
                track_raw.trim().parse::<i32>().ok().map(Some)
            } else {
                Some(None)
            };

            // In batch, None means "this column stays as it is" — exactly
            // what update_track_metadata's Options already say.
            let (title_arg, artist_arg, album_arg) = if batch {
                (
                    None,
                    (!artist.trim().is_empty()).then_some(artist.as_str()),
                    (!album.trim().is_empty()).then_some(album.as_str()),
                )
            } else {
                (
                    Some(title.as_str()),
                    Some(artist.as_str()),
                    Some(album.as_str()),
                )
            };

            for id in &ids {
                if let Err(e) = db_m.update_track_metadata(
                    id,
                    title_arg,
                    artist_arg,
                    album_arg,
                    None,
                    if batch { None } else { track_number },
                    None,
                ) {
                    eprintln!("no se pudieron guardar los metadatos: {e}");
                }
            }

            // The caches the table sorts and filters from, kept in step so
            // the rows repaint without a database round trip.
            {
                let mut st = st.borrow_mut();
                let apply = |t: &mut tunante_core::db::models::Track| {
                    if let Some(v) = title_arg {
                        t.title = v.to_string();
                    }
                    if let Some(v) = artist_arg {
                        t.artist = v.to_string();
                    }
                    if let Some(v) = album_arg {
                        t.album = v.to_string();
                    }
                    if !batch {
                        if let Some(tn) = track_number {
                            t.track_number = tn;
                        }
                    }
                };
                st.all
                    .iter_mut()
                    .filter(|t| ids.contains(&t.id))
                    .for_each(apply);
                st.tracks
                    .iter_mut()
                    .filter(|t| ids.contains(&t.id))
                    .for_each(apply);
                rebuild_table(&mut st, &model);
            }
            // The tree and grids read the database, so they just re-read.
            refresh_library(&ui, &tree_m, &db_m, &views_m);
            ui.set_editing_metadata(false);
        });
    }

    {
        let (db_t, st, model) = (db.clone(), table_state.clone(), table_model.clone());
        let weak = ui.as_weak();
        ui.on_table_faved_changed(move |faved| {
            let Some(ui) = weak.upgrade() else { return };
            let mut st = st.borrow_mut();
            // Favoritos can be the first thing clicked in a session, before
            // the pane's lazy init ever fired.
            if !st.built {
                st.built = true;
                st.all = db_t.get_all_tracks().unwrap_or_default();
            }
            st.scope = if faved { Scope::Faved } else { Scope::Library };
            rebuild_table(&mut st, &model);
            ui.set_table_faved(faved);
            ui.set_table_scope_kind(SharedString::from(""));
            ui.set_table_folder_id(SharedString::from(""));
            ui.set_table_scope_label(SharedString::from(""));
        });
    }

    {
        let (player, queue_model) = (player.clone(), queue_model.clone());
        let weak = ui.as_weak();
        ui.on_stop_playback(move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(p) = player.borrow_mut().as_mut() {
                p.stop();
                push_now_playing(&ui, p);
                sync_queue_marker(p, &queue_model);
            }
        });
    }
    {
        let (db_r, st, model, player) = (
            db.clone(),
            table_state.clone(),
            table_model.clone(),
            player.clone(),
        );
        let weak = ui.as_weak();
        ui.on_rate_now(move |stars| {
            let Some(ui) = weak.upgrade() else { return };
            let track = player
                .borrow()
                .as_ref()
                .and_then(|p| p.current().cloned());
            let Some(track) = track else { return };
            // Same toggle rule as the table: the star it already has clears —
            // and in single-star mode the one star flips between 0 and 5.
            let current = ui.get_now_rating();
            let mode = ui.get_star_display_mode();
            let new = if mode == 1 {
                if current > 0 { 0 } else { 5 }
            } else if current == stars {
                0
            } else {
                stars
            };
            if let Err(e) = db_r.set_track_rating(&track.id, new) {
                eprintln!("no se pudo guardar la puntuación: {e}");
                return;
            }
            let order = db_r
                .get_setting("rating_source_priority")
                .ok()
                .flatten();
            if !netui::is_remote(&track.path) {
                let path = track.path.clone();
                std::thread::spawn(move || {
                    if let Err(e) = tunante_helper::rate(
                        std::path::Path::new(&path),
                        new,
                        order.as_deref(),
                        std::time::Duration::from_secs(20),
                    ) {
                        eprintln!("no se pudo escribir la puntuación en disco: {e}");
                    }
                });
            }
            ui.set_now_rating(new);
            ui.set_now_stars(SharedString::from(stars_for_mode(new, mode)));
            refresh_counts(&db_r, &ui);
            let mut st = st.borrow_mut();
            if st.built {
                for t in st.all.iter_mut().filter(|t| t.path == track.path) {
                    t.rating = new;
                }
                rebuild_table(&mut st, &model);
            }
        });
    }

    {
        let (player, weak) = (player.clone(), ui.as_weak());
        let last_vol = Rc::new(std::cell::Cell::new(0.8f32));
        ui.on_toggle_mute(move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(p) = player.borrow_mut().as_mut() {
                if p.volume() > 0.001 {
                    last_vol.set(p.volume());
                    p.set_volume(0.0);
                } else {
                    // Back to where it was — or the old desktop's 0.8 when
                    // nobody remembers.
                    p.set_volume(last_vol.get().max(0.05));
                }
                ui.set_volume(p.volume());
            }
        });
    }
    {
        let (db, weak, player) = (db.clone(), ui.as_weak(), player.clone());
        let last_fade = Rc::new(std::cell::Cell::new(4i32));
        ui.on_toggle_crossfade(move || {
            let Some(ui) = weak.upgrade() else { return };
            let current = ui.get_crossfade_secs();
            let next = if current > 0 {
                last_fade.set(current);
                0
            } else {
                last_fade.get()
            };
            ui.set_crossfade_secs(next);
            let _ = db.set_setting(
                "fade_on_track_change",
                if next > 0 { "true" } else { "false" },
            );
            if next > 0 {
                let _ = db.set_setting("fade_seconds", &next.to_string());
            }
            if let Some(p) = player.borrow_mut().as_mut() {
                let engine = p.engine_mut();
                engine.set_fade_on_track_change(next > 0);
                if next > 0 {
                    engine.set_fade_seconds(next as f32);
                }
            }
        });
    }
    {
        let (st, player, model) = (table_state.clone(), player.clone(), table_model.clone());
        let (db_now, played_scope_n) = (db.clone(), played_scope.clone());
        let (tree_n, views_n) = (tree.clone(), views.clone());
        let weak = ui.as_weak();
        ui.on_now_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            // Clicking the name jumps to the exact list the track was played
            // from — Favoritos to Favoritos, a console to its console — and
            // centres it, whatever the table had been narrowed to since.
            let path = match player.borrow().as_ref().and_then(|p| p.current().map(|t| t.path.clone())) {
                Some(p) => p,
                None => return,
            };
            let scope = played_scope_n.borrow().clone();
            // Played from the tree: back to the tree, ancestors open, the
            // track's row scrolled into the middle — not to the table.
            if ui.get_desktop() {
                if let Scope::Tree(_) = &scope {
                    {
                        let mut t = tree_n.borrow_mut();
                        t.mode = library::Mode::Tree;
                        t.nav.clear();
                        t.reveal(&path);
                    }
                    ui.set_library_mode(0);
                    ui.set_desktop_centre(1);
                    refresh_library(&ui, &tree_n, &db_now, &views_n);
                    let row = tree_n.borrow().rows(&db_now).iter().position(|r| r.path == path);
                    if let Some(i) = row {
                        ui.set_library_reveal_row(i as i32);
                        ui.set_library_reveal_tick(ui.get_library_reveal_tick() + 1);
                    }
                    return;
                }
            }
            let mut st = st.borrow_mut();
            if !st.built {
                st.built = true;
                st.all = db_now.get_all_tracks().unwrap_or_default();
            }
            // Already showing that list, only scrolled away? Don't rebuild —
            // rebuilding resets the scroll and races the centre. Just find the
            // track and centre it. This is the everyday case: play, scroll, click.
            let already_here = st.scope == scope && st.filter.is_empty();
            if !already_here {
                st.filter.clear();
                // Lists with a hand-made order keep it; the rest sort by column.
                let keeps_order = matches!(scope, Scope::Playlist { .. } | Scope::Queue { .. });
                if keeps_order {
                    st.sort_key = "__scope__".to_string();
                } else if st.sort_key == "__scope__" {
                    st.sort_key = "title".to_string();
                }
                st.scope = scope;
                let (kind, id) = st.scope.tag();
                let faved = matches!(st.scope, Scope::Faved);
                ui.set_table_filter(SharedString::new());
                ui.set_table_faved(faved);
                ui.set_table_scope_kind(SharedString::from(kind));
                ui.set_table_folder_id(SharedString::from(id));
                ui.set_table_scope_label(SharedString::from(scope_label(&db_now, &st.scope)));
                rebuild_table(&mut st, &model);
                ui.set_table_sort_col(if keeps_order {
                    -1
                } else {
                    st.visible.iter().position(|k| k == &st.sort_key).map(|i| i as i32).unwrap_or(-1)
                });
            }
            if let Some(i) = st.tracks.iter().position(|t| t.path == path) {
                st.selected = std::iter::once(i).collect();
                st.anchor = i;
                repaint_selection(&st, &model);
                ui.set_table_cursor(-1);
                ui.set_table_cursor(i as i32);
                ui.set_table_center_row(i as i32);
                ui.set_table_center_tick(ui.get_table_center_tick() + 1);
            }
        });
    }

    // --- Pinned folders ------------------------------------------------------
    //
    // The database supported them from day one; this is the sidebar finally
    // asking. Pin from the table's context menu, open from the sidebar
    // (narrows the table to that subtree), unpin from the hover ✕.
    let pinned_model = Rc::new(VecModel::from(Vec::<PinnedRow>::new()));
    ui.set_pinned_folders(ModelRc::from(pinned_model.clone()));
    refresh_pinned(&db, &pinned_model);
    refresh_counts(&db, &ui);
    let folders_model = Rc::new(VecModel::from(Vec::<FolderRow>::new()));
    ui.set_library_folders(ModelRc::from(folders_model.clone()));
    refresh_library_folders(&db, &folders_model);
    // Network folders: the `Net` global and its callbacks (netview.rs).
    let net_ctx = Rc::new(netview::Ctx {
        ui: ui.as_weak(),
        db: db.clone(),
        netui: netui.clone(),
        net: net.clone(),
        player: player.clone(),
        tree: tree.clone(),
        views: views.clone(),
        table_state: table_state.clone(),
        table_model: table_model.clone(),
        columns_model: columns_model.clone(),
        choices_model: choices_model.clone(),
        pinned_model: pinned_model.clone(),
        library_dirty: library_dirty.clone(),
    });
    netview::wire(&ui, net_ctx.clone());
    let consoles_side = Rc::new(VecModel::from(Vec::<PlaylistRow>::new()));
    ui.set_sidebar_consoles(ModelRc::from(consoles_side.clone()));
    {
        let (db_c, tree_c, model) = (db.clone(), tree.clone(), consoles_side.clone());
        refresh_sidebar_consoles(&db_c, &tree_c, &model);
    }
    {
        let (tree_c, db_c, views_c) = (tree.clone(), db.clone(), views.clone());
        let weak = ui.as_weak();
        ui.on_console_opened(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            tree_c.borrow_mut().mode = library::Mode::Consoles;
            tree_c.borrow_mut().nav.clear();
            tree_c.borrow_mut().nav.push(format!("consola:{id}"));
            // 2 is Consolas. It used to say 1 (Discos), which lit the wrong
            // entry in the sidebar while the grid below showed the console.
            ui.set_library_mode(2);
            refresh_library(&ui, &tree_c, &db_c, &views_c);
        });
    }
    {
        let (db_c, player_c, queue_c) = (db.clone(), player.clone(), queue_model.clone());
        let played_scope_c = played_scope.clone();
        let weak = ui.as_weak();
        ui.on_console_played(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            let tracks: Vec<_> = db_c
                .get_all_tracks()
                .unwrap_or_default()
                .into_iter()
                .filter(|t| tunante_core::console::key_of(t) == id.as_str())
                .collect();
            *played_scope_c.borrow_mut() = Scope::Console(id.to_string());
            play_collection(&ui, &player_c, &queue_c, tracks);
        });
    }
    // Middle click on any sidebar collection: one track out of it, at random.
    // The collection still becomes the playing context, so what follows is the
    // rest of it — the alternative, playing one track and stopping, is a dead
    // end nobody asks for twice.
    {
        let (db_r, player_r, queue_r) = (db.clone(), player.clone(), queue_model.clone());
        let played_scope_r = played_scope.clone();
        let weak = ui.as_weak();
        ui.on_random_from(move |kind, id| {
            let Some(ui) = weak.upgrade() else { return };
            let (tracks, scope) = match kind.as_str() {
                "faved" => (db_r.get_faved_tracks().unwrap_or_default(), Scope::Faved),
                "queue" => {
                    let tracks = player_r
                        .borrow()
                        .as_ref()
                        .map(|p| p.user_queue().to_vec())
                        .unwrap_or_default();
                    let paths = tracks.iter().map(|t| t.path.clone()).collect();
                    (tracks, Scope::Queue { paths })
                }
                "folder" => {
                    let Some(folder) = sidebar_folder_path(&db_r, &id) else { return };
                    let tracks = db_r.get_tracks_by_folder(&folder).unwrap_or_default();
                    (tracks, Scope::Folder(folder))
                }
                "console" => {
                    let tracks: Vec<_> = db_r
                        .get_all_tracks()
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|t| tunante_core::console::key_of(t) == id.as_str())
                        .collect();
                    (tracks, Scope::Console(id.to_string()))
                }
                "playlist" => {
                    let tracks = db_r.get_playlist_tracks(&id).unwrap_or_default();
                    let ids = tracks.iter().map(|t| t.id.clone()).collect();
                    (tracks, Scope::Playlist { ids, id: id.to_string() })
                }
                _ => (db_r.get_all_tracks().unwrap_or_default(), Scope::Library),
            };
            if tracks.is_empty() {
                return;
            }
            *played_scope_r.borrow_mut() = scope;
            let start = random_index(tracks.len());
            if let Some(p) = player_r.borrow_mut().as_mut() {
                p.set_tracks(tracks);
                match p.play_index(start) {
                    Ok(()) => push_now_playing(&ui, p),
                    Err(e) => show_play_error(&ui, &e),
                }
                refresh_queue(p, &queue_r);
            }
        });
    }
    // Where the queue lives (desktop): 0 entrada en el sidebar, 1 lista en el
    // sidebar, 2 panel derecho. Default is the sidebar entry.
    ui.set_queue_placement(
        db.get_setting("queue_placement")
            .ok()
            .flatten()
            .and_then(|v| v.parse::<i32>().ok())
            .filter(|v| (0..=2).contains(v))
            .unwrap_or(0),
    );
    {
        let (db, weak) = (db.clone(), ui.as_weak());
        ui.on_cycle_queue_placement(move || {
            let Some(ui) = weak.upgrade() else { return };
            // Two placements only: 0 a sidebar entry, 2 the right panel. The
            // old inline-list mode (1) was dropped.
            let next = if ui.get_queue_placement() == 2 { 0 } else { 2 };
            ui.set_queue_placement(next);
            let _ = db.set_setting("queue_placement", &next.to_string());
        });
    }
    // Whether the Cola view stays put with nothing queued or only appears once
    // there is a queue. Independent of placement: it gates both the sidebar
    // entry and the right panel.
    ui.set_queue_always_visible(
        db.get_setting("queue_always_visible")
            .ok()
            .flatten()
            .map(|v| v == "true")
            .unwrap_or(false),
    );
    {
        let (db, weak) = (db.clone(), ui.as_weak());
        ui.on_toggle_queue_always_visible(move || {
            let Some(ui) = weak.upgrade() else { return };
            let next = !ui.get_queue_always_visible();
            ui.set_queue_always_visible(next);
            let _ = db.set_setting("queue_always_visible", if next { "true" } else { "false" });
        });
    }
    {
        let (st, model, player_q, db) = (table_state.clone(), table_model.clone(), player.clone(), db.clone());
        let weak = ui.as_weak();
        ui.on_queue_opened_in_table(move || {
            let Some(ui) = weak.upgrade() else { return };
            // The queue is what was hand-queued, nothing more — the playing
            // context is not part of it.
            let paths: Vec<String> = player_q
                .borrow()
                .as_ref()
                .map(|p| p.user_queue().iter().map(|t| t.path.clone()).collect())
                .unwrap_or_default();
            let mut st = st.borrow_mut();
            if !st.built {
                st.built = true;
                st.all = db.get_all_tracks().unwrap_or_default();
            }
            st.scope = Scope::Queue { paths };
            st.sort_key = "__scope__".to_string();
            rebuild_table(&mut st, &model);
            ui.set_table_faved(false);
            ui.set_table_scope_kind(SharedString::from("queue"));
            ui.set_table_folder_id(SharedString::from(""));
            ui.set_table_scope_label(SharedString::from(scope_label(&db, &st.scope)));
            ui.set_table_sort_col(-1);
        });
    }

    // The grande shell shows a console or a playlist in the powerful table,
    // not the phone grid — the old desktop's context-aware TrackList.
    {
        let (db_c, st, model) = (db.clone(), table_state.clone(), table_model.clone());
        let weak = ui.as_weak();
        ui.on_console_opened_in_table(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            let mut st = st.borrow_mut();
            if !st.built {
                st.built = true;
                st.all = db_c.get_all_tracks().unwrap_or_default();
            }
            st.scope = Scope::Console(id.to_string());
            rebuild_table(&mut st, &model);
            ui.set_table_faved(false);
            ui.set_table_scope_kind(SharedString::from("console"));
            ui.set_table_scope_label(SharedString::from(scope_label(&db_c, &st.scope)));
            ui.set_table_folder_id(id);
            ui.set_table_sort_col(
                st.visible.iter().position(|k| k == &st.sort_key).map(|i| i as i32).unwrap_or(-1),
            );
        });
    }
    {
        let (db_c, st, model) = (db.clone(), table_state.clone(), table_model.clone());
        let weak = ui.as_weak();
        ui.on_playlist_opened_in_table(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            // Ordered ids from the playlist, resolved against `all` on rebuild.
            let ids: Vec<String> = db_c
                .get_playlist_tracks(&id)
                .unwrap_or_default()
                .into_iter()
                .map(|t| t.id)
                .collect();
            let mut st = st.borrow_mut();
            if !st.built {
                st.built = true;
                st.all = db_c.get_all_tracks().unwrap_or_default();
            }
            st.scope = Scope::Playlist { ids, id: id.to_string() };
            // Enter on stored order: the sentinel sort shows no column arrow
            // until the user picks one.
            st.sort_key = "__scope__".to_string();
            rebuild_table(&mut st, &model);
            ui.set_table_faved(false);
            ui.set_table_scope_kind(SharedString::from("playlist"));
            ui.set_table_scope_label(SharedString::from(scope_label(&db_c, &st.scope)));
            ui.set_table_folder_id(id);
            ui.set_table_sort_col(-1);
        });
    }
    {
        let (db_c, st, model) = (db.clone(), table_state.clone(), table_model.clone());
        let (plmodel, allpl) = (playlists_model.clone(), all_playlists_model.clone());
        ui.on_table_remove_from_playlist(move |index| {
            let mut st = st.borrow_mut();
            let Scope::Playlist { id, .. } = st.scope.clone() else { return };
            let i = index as usize;
            // The whole selection when the clicked row is in it, else just it
            // — the old desktop's Delete removed everything selected.
            let ids: Vec<String> = if st.selected.len() > 1 && st.selected.contains(&i) {
                let mut idx: Vec<usize> = st.selected.iter().copied().collect();
                idx.sort_unstable();
                idx.iter().filter_map(|&j| st.tracks.get(j).map(|t| t.id.clone())).collect()
            } else {
                st.tracks.get(i).map(|t| t.id.clone()).into_iter().collect()
            };
            if ids.is_empty() {
                return;
            }
            for track_id in &ids {
                let _ = db_c.remove_track_from_playlist(&id, track_id);
            }
            // Re-resolve the playlist's ids and rebuild in place.
            let ids: Vec<String> = db_c
                .get_playlist_tracks(&id)
                .unwrap_or_default()
                .into_iter()
                .map(|t| t.id)
                .collect();
            st.scope = Scope::Playlist { ids, id: id.clone() };
            rebuild_table(&mut st, &model);
            drop(st);
            // The sidebar counts move with it.
            refresh_playlists_models(&db_c, &plmodel, &allpl);
        });
    }
    {
        let (st, model) = (table_state.clone(), table_model.clone());
        let weak = ui.as_weak();
        ui.on_table_scope_cleared(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut st = st.borrow_mut();
            st.scope = Scope::Library;
            if st.sort_key == "__scope__" {
                st.sort_key = "title".to_string();
            }
            rebuild_table(&mut st, &model);
            ui.set_table_faved(false);
            ui.set_table_scope_kind(SharedString::from(""));
            ui.set_table_folder_id(SharedString::from(""));
            ui.set_table_scope_label(SharedString::from(""));
            ui.set_table_sort_col(
                st.visible.iter().position(|k| k == &st.sort_key).map(|i| i as i32).unwrap_or(-1),
            );
        });
    }
    // The folder sheet's four new verbs, path-based.
    {
        let (db_p, player_p, queue_model_p) = (db.clone(), player.clone(), queue_model.clone());
        let weak = ui.as_weak();
        ui.on_library_play_path(move |path| {
            let Some(ui) = weak.upgrade() else { return };
            // get_tracks_by_folder already answers for the whole subtree.
            let tracks = db_p.get_tracks_by_folder(&path).unwrap_or_default();
            // Same intent as the tap: this folder becomes the playlist; the
            // priority queue stays.
            play_collection(&ui, &player_p, &queue_model_p, tracks);
        });
    }
    {
        // "Abrir" in the long-press sheet: look inside a folder or category
        // without playing it — the browse the tap no longer does.
        let (tree_o, db_o, views_o) = (tree.clone(), db.clone(), views.clone());
        let weak = ui.as_weak();
        ui.on_library_open_path(move |path| {
            let Some(ui) = weak.upgrade() else { return };
            tree_o.borrow_mut().nav.push(path.to_string());
            refresh_library(&ui, &tree_o, &db_o, &views_o);
        });
    }
    {
        let (db_p, target, sugg) = (db.clone(), reclass_target.clone(), sugg_model.clone());
        let weak = ui.as_weak();
        ui.on_library_reclassify_path(move |path| {
            let Some(ui) = weak.upgrade() else { return };
            let Some(t) = db_p
                .get_tracks_by_folder(&path)
                .unwrap_or_default()
                .into_iter()
                .next()
            else {
                return;
            };
            // Right-clicking `Disc 2` in the tree corrects the game it is a
            // disc of, and the heading names that game so Guardar is honest.
            let folder = {
                let lifted = tunante_core::classify::correction_folder_of(&t.path);
                if lifted.len() < path.len() && path.starts_with(lifted.as_str()) {
                    lifted
                } else {
                    path.to_string()
                }
            };
            *target.borrow_mut() = Some(ReclassTarget {
                folders: vec![folder.clone()],
                tracks: vec![t.path.clone()],
            });
            let folder_name = std::path::Path::new(folder.as_str())
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| folder.clone());
            ui.set_reclass_selection_count(1);
            ui.set_reclass_selection_folders(1);
            ui.set_reclass_heading(SharedString::from(folder_name));
            ui.set_reclass_scope_folder(true);
            ui.set_reclass_console_filter(SharedString::new());
            ui.set_consoles(ModelRc::new(VecModel::from(consoles_for_filter(""))));
            ui.set_reclass_console(SharedString::from(t.console_id.as_str()));
            ui.set_reclass_game(SharedString::from(t.game.as_str()));
            sugg.set_vec(Vec::new());
            ui.set_reclassifying(true);
        });
    }
    {
        let (db_p, model) = (db.clone(), pinned_model.clone());
        ui.on_library_pin_path(move |path| {
            let _ = db_p.add_pinned_folder(&uuid::Uuid::new_v4().to_string(), &path);
            refresh_pinned(&db_p, &model);
        });
    }
    ui.on_library_reveal_path(|path| {
        if netui::is_remote(&path) {
            return;
        }
        integrate::reveal(&std::path::Path::new(path.as_str()).join("."));
    });

    {
        let (db_f, model) = (db.clone(), folders_model.clone());
        let sync = sync_watches.clone();
        ui.on_folder_watch_toggled(move |id, on| {
            if let Err(e) = db_f.toggle_folder_watching(&id, on) {
                eprintln!("no se pudo cambiar la vigilancia: {e}");
                return;
            }
            sync();
            refresh_library_folders(&db_f, &model);
        });
    }
    {
        let (db_f, model) = (db.clone(), folders_model.clone());
        let sync = sync_watches.clone();
        let dirty = library_dirty.clone();
        ui.on_folder_removed(move |id| {
            let folders = db_f.get_monitored_folders().unwrap_or_default();
            let Some(folder) = folders.iter().find(|f| f.id == id.as_str()) else {
                return;
            };
            // A network source leaves only through its own "Quitar", which
            // also drops its net_sources row.
            if tunante_core::netroot::is_in_mirror_str(&folder.path) {
                return;
            }
            // Prune its tracks, but never the ones another root still
            // covers — nested folders were absorbed on add, and removal
            // must not take the survivors' music with it.
            let keep: Vec<String> = folders
                .iter()
                .filter(|f| f.id != id.as_str())
                .map(|f| f.path.clone())
                .collect();
            if let Err(e) = db_f.remove_monitored_folder(&id) {
                eprintln!("no se pudo quitar la carpeta: {e}");
                return;
            }
            match db_f.remove_tracks_by_folder_path_excluding(&folder.path, &keep) {
                Ok(n) => eprintln!("carpeta fuera: {} pistas menos", n),
                Err(e) => eprintln!("la carpeta se quitó pero la poda falló: {e}"),
            }
            sync();
            refresh_library_folders(&db_f, &model);
            dirty.store(true, std::sync::atomic::Ordering::Relaxed);
        });
    }
    {
        let (db_p, st) = (db.clone(), table_state.clone());
        let model = pinned_model.clone();
        ui.on_table_pin_folder(move |index| {
            let path = {
                let st = st.borrow();
                st.tracks.get(index as usize).map(|t| t.path.clone())
            };
            let Some(path) = path else { return };
            let (real, _) = tunante_core::vgm_path::parse_vgm_path(&path);
            let Some(folder) = std::path::Path::new(real).parent() else { return };
            let _ = db_p.add_pinned_folder(
                &uuid::Uuid::new_v4().to_string(),
                &folder.to_string_lossy(),
            );
            refresh_pinned(&db_p, &model);
        });
    }
    {
        let (db_p, st, model) = (db.clone(), table_state.clone(), table_model.clone());
        let weak = ui.as_weak();
        ui.on_folder_opened(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            let folder = sidebar_folder_path(&db_p, &id);
            let mut st = st.borrow_mut();
            if !st.built {
                st.built = true;
                st.all = db_p.get_all_tracks().unwrap_or_default();
            }
            st.scope = match folder {
                Some(f) => Scope::Folder(f),
                None => Scope::Library,
            };
            rebuild_table(&mut st, &model);
            let scoped = matches!(st.scope, Scope::Folder(_) | Scope::Tree(_));
            ui.set_table_faved(false);
            ui.set_table_scope_kind(SharedString::from(if scoped { "folder" } else { "" }));
            ui.set_table_folder_id(if scoped { id } else { SharedString::from("") });
            ui.set_table_scope_label(SharedString::from(scope_label(&db_p, &st.scope)));
        });
    }
    {
        let db_p = db.clone();
        ui.on_folder_revealed(move |id| {
            if let Some(path) = sidebar_folder_path(&db_p, &id).filter(|p| !netui::is_remote(p)) {
                // reveal() selects a file; for a folder, opening it plain is
                // the right verb, so hand it a child that may not exist and
                // let the fallback open the folder itself.
                integrate::reveal(&std::path::Path::new(&path).join("."));
            }
        });
    }
    {
        let (db_p, st, tmodel) = (db.clone(), table_state.clone(), table_model.clone());
        let model = pinned_model.clone();
        let weak = ui.as_weak();
        ui.on_folder_unpinned(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            let _ = db_p.remove_pinned_folder(&id);
            refresh_pinned(&db_p, &model);
            // Unpinning the folder that narrows the table widens it back.
            if ui.get_table_folder_id() == id {
                let mut st = st.borrow_mut();
                st.scope = Scope::Library;
                rebuild_table(&mut st, &tmodel);
                ui.set_table_scope_kind(SharedString::from(""));
                ui.set_table_folder_id(SharedString::from(""));
                ui.set_table_scope_label(SharedString::from(""));
            }
        });
    }

    {
        let (db_v, tree_v, views_v) = (db.clone(), tree.clone(), views.clone());
        let weak_v = ui.as_weak();
        ui.on_library_mode_changed(move |i| {
            let Some(ui) = weak_v.upgrade() else { return };
            // Keep the UI property in step: the desktop sidebar fires this
            // callback without touching library-mode, so without this the
            // embedded LibraryTab never switched its view (Listas especially).
            ui.set_library_mode(i);
            tree_v.borrow_mut().mode = library::Mode::from_index(i);
            // Changing view starts at the top of it. Coming back to Consoles
            // three levels into where you were last time is disorienting, and
            // the crumb would be the only clue.
            tree_v.borrow_mut().nav.clear();
            refresh_library(&ui, &tree_v, &db_v, &views_v);
        });
    }
    {
        let (db_v, tree_v, views_v) = (db.clone(), tree.clone(), views.clone());
        let weak_v = ui.as_weak();
        ui.on_library_columns_changed(move |_| {
            let Some(ui) = weak_v.upgrade() else { return };
            // Turning the phone changes how many cards fit, and the lines are
            // cut in Rust, so they have to be cut again.
            refresh_library(&ui, &tree_v, &db_v, &views_v);
        });
    }
    {
        let (db_v, tree_v, views_v) = (db.clone(), tree.clone(), views.clone());
        let weak_v = ui.as_weak();
        ui.on_library_back(move || {
            let Some(ui) = weak_v.upgrade() else { return };
            tree_v.borrow_mut().nav.pop();
            refresh_library(&ui, &tree_v, &db_v, &views_v);
        });
    }
    {
        let (db_v, tree_v, views_v) = (db.clone(), tree.clone(), views.clone());
        let (table_v, tmodel_v) = (table_state.clone(), table_model.clone());
        let (player_v, queue_model_v, played_scope_v) =
            (player.clone(), queue_model.clone(), played_scope.clone());
        let weak_v = ui.as_weak();
        ui.on_library_grid_tapped(move |path| {
            let Some(ui) = weak_v.upgrade() else { return };
            // On the desktop a grid card that holds tracks — a console, a disc
            // or a game — opens the powerful table filtered to it, not the
            // phone's list. The phone always navigates in.
            if ui.get_desktop() {
                if let Some(console) = path.strip_prefix("consola:") {
                    ui.invoke_console_opened_in_table(SharedString::from(console));
                    ui.set_show_table_tick(ui.get_show_table_tick() + 1);
                    return;
                }
                let scope = if let Some(game) = path.strip_prefix("juego:") {
                    Scope::Game(game.to_string())
                } else if let Some(artist) = path.strip_prefix("artista:") {
                    Scope::Artist(artist.to_string())
                } else {
                    // A disc/album is a real folder.
                    Scope::Folder(path.to_string())
                };
                open_scope_in_table(&ui, &db_v, &table_v, &tmodel_v, scope);
                return;
            }
            // The phone plays the tapped collection — a disc, a game or a
            // console — and its tracks become the playing context, which the
            // Now Playing queue list shows. Resolve them by the card's prefix.
            let tracks: Vec<_> = if let Some(console) = path.strip_prefix("consola:") {
                db_v
                    .get_all_tracks()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|t| tunante_core::console::key_of(t) == console)
                    .collect()
            } else if let Some(game) = path.strip_prefix("juego:") {
                let all = db_v.get_all_tracks().unwrap_or_default();
                tunante_core::games::tracks_of(&all, game)
                    .into_iter()
                    .cloned()
                    .collect()
            } else if let Some(artist) = path.strip_prefix("artista:") {
                let all = db_v.get_all_tracks().unwrap_or_default();
                tunante_core::artists::tracks_of(&all, artist)
                    .into_iter()
                    .cloned()
                    .collect()
            } else {
                db_v.get_tracks_by_folder(&path).unwrap_or_default()
            };
            if tracks.is_empty() {
                // A parent with no direct tracks (or nothing found): navigate in
                // instead, so the grid still drills down where there is nothing
                // to play.
                tree_v.borrow_mut().nav.push(path.to_string());
                refresh_library(&ui, &tree_v, &db_v, &views_v);
                return;
            }
            *played_scope_v.borrow_mut() = if let Some(c) = path.strip_prefix("consola:") {
                Scope::Console(c.to_string())
            } else if let Some(g) = path.strip_prefix("juego:") {
                Scope::Game(g.to_string())
            } else if let Some(a) = path.strip_prefix("artista:") {
                Scope::Artist(a.to_string())
            } else {
                Scope::Folder(path.to_string())
            };
            // A tap on a category replaces the PLAYLIST — the context that
            // next/previous walk — and leaves the priority queue alone: what
            // you queued by hand still plays first, then this (jjolmo,
            // 2026-09-05, second pass: "queue" meant the context, not the
            // prioritised songs). The desktop branch above never reaches here.
            play_collection(&ui, &player_v, &queue_model_v, tracks);
            ui.set_tab(0);
        });
    }

    // --- Playlists -----------------------------------------------------------
    {
        let (db_v, tree_v, views_v) = (db.clone(), tree.clone(), views.clone());
        let weak_v = ui.as_weak();
        ui.on_playlist_open_requested(move |id| {
            let Some(ui) = weak_v.upgrade() else { return };
            {
                let mut t = tree_v.borrow_mut();
                // Same `nav` the grid views use, so the crumb strip and
                // `on_library_back` work here without a line of new navigation.
                t.nav.push(id.to_string());
                // Entering a playlist with the search box still narrowing the
                // list of playlists would hide most of what is inside it.
                t.filter.clear();
            }
            ui.set_search(SharedString::from(""));
            refresh_library(&ui, &tree_v, &db_v, &views_v);
        });
    }
    {
        let (db_v, tree_v, views_v) = (db.clone(), tree.clone(), views.clone());
        let weak_v = ui.as_weak();
        ui.on_playlist_create(move |name| {
            let Some(ui) = weak_v.upgrade() else { return };
            let name = name.trim().to_string();
            // Un nombre en blanco deja la lista sin migas, y la tira de volver
            // sólo existe si hay migas: entrar en ella sería quedarse dentro.
            // La interfaz ya lo impide; esto es la red de abajo.
            if name.is_empty() {
                return;
            }
            if let Err(e) = db_v.create_playlist_named(&name) {
                eprintln!("no se pudo crear la lista: {e}");
                return;
            }
            refresh_library(&ui, &tree_v, &db_v, &views_v);
        });
    }
    {
        let (db_v, tree_v, views_v) = (db.clone(), tree.clone(), views.clone());
        let roots_v = roots.clone();
        let weak_v = ui.as_weak();
        ui.on_add_path_to_playlist(move |path, deep, playlist_id| {
            let Some(ui) = weak_v.upgrade() else { return };
            add_to_playlist(
                &ui, &db_v, &tree_v, &views_v, &roots_v, &path, deep, &playlist_id,
            );
        });
    }
    {
        let (db_v, tree_v, views_v) = (db.clone(), tree.clone(), views.clone());
        let roots_v = roots.clone();
        let weak_v = ui.as_weak();
        ui.on_add_path_to_new_playlist(move |path, deep, name| {
            let Some(ui) = weak_v.upgrade() else { return };
            let name = name.trim().to_string();
            if name.is_empty() {
                return;
            }
            match db_v.create_playlist_named(&name) {
                Ok(id) => add_to_playlist(
                    &ui, &db_v, &tree_v, &views_v, &roots_v, &path, deep, &id,
                ),
                Err(e) => eprintln!("no se pudo crear la lista: {e}"),
            }
        });
    }
    {
        let (db_v, tree_v, player_v, queue_v) =
            (db.clone(), tree.clone(), player.clone(), queue_model.clone());
        ui.on_playlist_enqueue_all(move || {
            let Some(id) = tree_v.borrow().nav.first().cloned() else { return };
            enqueue_playlist(&db_v, &player_v, &queue_v, &id);
        });
    }
    {
        let (db_v, player_v, queue_v) = (db.clone(), player.clone(), queue_model.clone());
        ui.on_playlist_enqueue_id(move |id| {
            enqueue_playlist(&db_v, &player_v, &queue_v, &id);
        });
    }
    {
        let (db_v, tree_v, views_v) = (db.clone(), tree.clone(), views.clone());
        let weak_v = ui.as_weak();
        ui.on_playlist_track_removed(move |path| {
            let Some(ui) = weak_v.upgrade() else { return };
            let Some(pid) = tree_v.borrow().nav.first().cloned() else { return };
            let Ok(Some(track)) = db_v.get_track_by_path(&path) else { return };
            if let Err(e) = db_v.remove_track_from_playlist(&pid, &track.id) {
                eprintln!("no se pudo quitar de la lista: {e}");
                return;
            }
            refresh_library(&ui, &tree_v, &db_v, &views_v);
        });
    }
    {
        let (db_v, tree_v, views_v) = (db.clone(), tree.clone(), views.clone());
        let weak_v = ui.as_weak();
        ui.on_playlist_reordered(move |from, to| {
            let Some(ui) = weak_v.upgrade() else { return };
            let Some(pid) = tree_v.borrow().nav.first().cloned() else { return };
            let mut tracks = db_v.get_playlist_tracks(&pid).unwrap_or_default();

            let from = from.max(0) as usize;
            if from >= tracks.len() {
                return;
            }
            // El destino se recorta en vez de descartarse: arrastrar más allá del
            // final quiere decir "al final", no "no me hagas caso".
            let to = to.clamp(0, tracks.len() as i32 - 1) as usize;
            if from == to {
                return;
            }

            let moved = tracks.remove(from);
            tracks.insert(to, moved);
            let ids: Vec<String> = tracks.into_iter().map(|t| t.id).collect();
            if let Err(e) = db_v.reorder_playlist_tracks(&pid, &ids) {
                eprintln!("no se pudo reordenar la lista: {e}");
                return;
            }
            refresh_library(&ui, &tree_v, &db_v, &views_v);
        });
    }
    {
        let (db_v, tree_v, views_v) = (db.clone(), tree.clone(), views.clone());
        let weak_v = ui.as_weak();
        ui.on_playlist_rename(move |id, name| {
            let Some(ui) = weak_v.upgrade() else { return };
            let name = name.trim().to_string();
            if name.is_empty() {
                return;
            }
            if let Err(e) = db_v.rename_playlist(&id, &name) {
                eprintln!("no se pudo renombrar la lista: {e}");
                return;
            }
            refresh_library(&ui, &tree_v, &db_v, &views_v);
        });
    }
    {
        let (db_v, tree_v, views_v) = (db.clone(), tree.clone(), views.clone());
        let weak_v = ui.as_weak();
        ui.on_playlist_delete(move |id| {
            let Some(ui) = weak_v.upgrade() else { return };
            if let Err(e) = db_v.delete_playlist(&id) {
                eprintln!("no se pudo borrar la lista: {e}");
                return;
            }
            // Si estabas dentro de la que acaba de irse, salir. Quedarse sería
            // una vista sin nada y con unas migas que nombran a un fantasma.
            {
                let mut t = tree_v.borrow_mut();
                if t.nav.first().is_some_and(|open| *open == id.as_str()) {
                    t.nav.clear();
                }
            }
            refresh_library(&ui, &tree_v, &db_v, &views_v);
        });
    }

    // --- Swipes and the long-press menu: add to the queue, take out of it ---
    {
        let (db_folder, rows_folder, player_folder, queue_folder) =
            (db.clone(), rows_model.clone(), player.clone(), queue_model.clone());
        let roots_folder = roots.clone();
        let weak_folder = ui.as_weak();
        ui.on_library_enqueue_path(move |path, deep| {
            let Some(ui) = weak_folder.upgrade() else { return };
            let _ = &rows_folder;
            let tracks = tracks_for_path(&db_folder, &roots_folder, &path, deep);
            if tracks.is_empty() {
                return;
            }
            enqueue_all(&ui, &player_folder, &queue_folder, tracks);
        });
    }
    {
        let (player, queue_model) = (player.clone(), queue_model.clone());
        let (db, rows_model) = (db.clone(), rows_model.clone());
        let weak = ui.as_weak();
        ui.on_library_enqueued(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let Some(row) = rows_model.row_data(index as usize) else { return };
            if row.is_folder {
                return;
            }
            let path = row.path.to_string();
            let Ok(Some(track)) = db.get_track_by_path(&path) else { return };

            if let Some(p) = player.borrow_mut().as_mut() {
                p.enqueue(track);
                // Nothing was playing, so the queued track becomes the track.
                if p.current().is_none() {
                    let _ = p.next();
                    push_now_playing(&ui, p);
                }
                refresh_queue(p, &queue_model);
            }
        });
    }
    {
        let (player, queue_model) = (player.clone(), queue_model.clone());
        ui.on_queue_reordered(move |from, to| {
            if let Some(p) = player.borrow_mut().as_mut() {
                let (from, to) = (from.max(0) as usize, to.max(0) as usize);
                let u = p.user_queue().len();
                // Two sections, two orders; a drag across the border has no
                // meaning and does nothing.
                if from < u && to < u {
                    p.move_user(from, to);
                } else if from >= u && to >= u {
                    p.reorder(from - u, to - u);
                }
                refresh_queue(p, &queue_model);
            }
        });
    }
    {
        let (player, queue_model) = (player.clone(), queue_model.clone());
        let weak = ui.as_weak();
        ui.on_queue_cleared(move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(p) = player.borrow_mut().as_mut() {
                p.clear_queue();
                queue_model.set_vec(Vec::new());
                // Emptying the queue stops the music, so the Playing tab and
                // the mini-player have to stop claiming a track as well.
                push_now_playing(&ui, p);
            }
        });
    }
    {
        let (player, queue_model) = (player.clone(), queue_model.clone());
        ui.on_queue_removed(move |index| {
            if let Some(p) = player.borrow_mut().as_mut() {
                let i = index.max(0) as usize;
                let u = p.user_queue().len();
                if i < u {
                    p.dequeue_user(i);
                } else {
                    p.remove_from_queue(i - u);
                }
                refresh_queue(p, &queue_model);
            }
        });
    }

    // --- Queue: jump to a track ---------------------------------------------
    {
        let (player, queue_model) = (player.clone(), queue_model.clone());
        let weak = ui.as_weak();
        ui.on_queue_activated(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(p) = player.borrow_mut().as_mut() {
                let i = index.max(0) as usize;
                let u = p.user_queue().len();
                let ok = if i < u {
                    p.play_user(i).is_ok()
                } else {
                    p.play_index(i - u).is_ok()
                };
                if ok {
                    push_now_playing(&ui, p);
                    refresh_queue(p, &queue_model);
                }
            }
        });
    }

    // The landscape now-playing queue list plays a context track directly by
    // its index (no user-queue offset — this list is the context itself).
    {
        let (player, queue_model) = (player.clone(), queue_model.clone());
        let weak = ui.as_weak();
        ui.on_context_activated(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(p) = player.borrow_mut().as_mut() {
                let i = index.max(0) as usize;
                let cur = p.current_index().map(|c| c + 1).unwrap_or(0);
                let q = p.user_queue().len();
                let ok = if i < cur {
                    p.play_index(i).is_ok()
                } else if i < cur + q {
                    p.play_user(i - cur).is_ok()
                } else {
                    p.play_index(i - q).is_ok()
                };
                if ok {
                    push_now_playing(&ui, p);
                    refresh_queue(p, &queue_model);
                }
            }
        });
    }
    {
        // Swipe on a «Lista» row toggles priority: a playlist row goes into the
        // queue, a queued row leaves it.
        let (player, queue_model) = (player.clone(), queue_model.clone());
        let weak = ui.as_weak();
        ui.on_context_toggled(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(p) = player.borrow_mut().as_mut() {
                let i = index.max(0) as usize;
                let cur = p.current_index().map(|c| c + 1).unwrap_or(0);
                let q = p.user_queue().len();
                if i >= cur && i < cur + q {
                    p.dequeue_user(i - cur);
                } else {
                    let ci = if i < cur { i } else { i - q };
                    if let Some(t) = p.queue().tracks().get(ci).cloned() {
                        p.enqueue(t);
                    }
                }
                push_now_playing(&ui, p);
                refresh_queue(p, &queue_model);
            }
        });
    }
    {
        // Dragging a queued row of the «Lista» reorders the queue; the
        // playlist keeps its own order, so a drag that leaves the queued block
        // does nothing.
        let (player, queue_model) = (player.clone(), queue_model.clone());
        let weak = ui.as_weak();
        ui.on_context_reordered(move |from, to| {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(p) = player.borrow_mut().as_mut() {
                let cur = p.current_index().map(|c| c + 1).unwrap_or(0);
                let q = p.user_queue().len();
                let (from, to) = (from.max(0) as usize, to.max(0) as usize);
                if from >= cur && from < cur + q && to >= cur && to < cur + q {
                    p.move_user(from - cur, to - cur);
                    push_now_playing(&ui, p);
                    refresh_queue(p, &queue_model);
                }
            }
        });
    }
    {
        // "Vaciar la cola" empties what was prioritised, and only that: the
        // playlist and the track sounding are untouched.
        let (player, queue_model) = (player.clone(), queue_model.clone());
        let weak = ui.as_weak();
        ui.on_context_cleared(move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(p) = player.borrow_mut().as_mut() {
                p.clear_user_queue();
                push_now_playing(&ui, p);
                refresh_queue(p, &queue_model);
            }
        });
    }

    // --- Transport -----------------------------------------------------------
    {
        let player = player.clone();
        let weak = ui.as_weak();
        ui.on_toggle_play(move || {
            if let Some(p) = player.borrow_mut().as_mut() {
                p.toggle_play();
                if let Some(ui) = weak.upgrade() {
                    ui.set_playing(p.is_playing());
                }
            }
        });
    }
    {
        let (player, queue_model) = (player.clone(), queue_model.clone());
        let db_adopt = db.clone();
        let weak = ui.as_weak();
        ui.on_next_track(move || {
            if let Some(p) = player.borrow_mut().as_mut() {
                let _ = p.next();
                adopt_pending_context(p, &db_adopt);
                if let Some(ui) = weak.upgrade() {
                    push_now_playing(&ui, p);
                }
                sync_queue_marker(p, &queue_model);
            }
        });
    }
    {
        let (player, queue_model) = (player.clone(), queue_model.clone());
        let weak = ui.as_weak();
        ui.on_prev_track(move || {
            if let Some(p) = player.borrow_mut().as_mut() {
                let _ = p.prev();
                if let Some(ui) = weak.upgrade() {
                    push_now_playing(&ui, p);
                }
                sync_queue_marker(p, &queue_model);
            }
        });
    }

    {
        let player = player.clone();
        let weak = ui.as_weak();
        ui.on_cycle_repeat(move || {
            use tunante_core::RepeatMode::*;
            if let Some(p) = player.borrow_mut().as_mut() {
                // Off → All → One → Off. The order most players use, and the one
                // where the destructive-looking mode is hardest to reach by
                // accident.
                p.set_repeat(match p.repeat() {
                    Off => All,
                    All => One,
                    One => Off,
                });
                if let Some(ui) = weak.upgrade() {
                    push_now_playing(&ui, p);
                }
            }
        });
    }
    {
        let player = player.clone();
        let weak = ui.as_weak();
        ui.on_toggle_shuffle(move || {
            if let Some(p) = player.borrow_mut().as_mut() {
                let on = !p.shuffle();
                p.set_shuffle(on);
                if let Some(ui) = weak.upgrade() {
                    push_now_playing(&ui, p);
                }
            }
        });
    }
    {
        let player = player.clone();
        let weak = ui.as_weak();
        ui.on_seek_to(move |ms| {
            if let Some(p) = player.borrow_mut().as_mut() {
                p.seek(ms.max(0) as u64);
                if let Some(ui) = weak.upgrade() {
                    ui.set_position_ms(p.position_ms() as i32);
                }
            }
        });
    }

    // --- Settings -------------------------------------------------------------
    let sleep = Rc::new(RefCell::new(session::SleepTimer::new()));

    {
        let player = player.clone();
        let weak = ui.as_weak();
        ui.on_set_volume(move |v| {
            if let Some(p) = player.borrow_mut().as_mut() {
                p.set_volume(v);
                if let Some(ui) = weak.upgrade() {
                    ui.set_volume(p.volume());
                }
            }
        });
    }
    {
        let sleep = sleep.clone();
        let weak = ui.as_weak();
        ui.on_cycle_sleep(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut t = sleep.borrow_mut();
            // off → 15 → 30 → 60 → off. Enough choices to be useful, few
            // enough to reach by tapping rather than by picking from a list.
            let next = if !t.is_running() {
                15
            } else {
                match t.remaining_minutes() {
                    0..=15 => 30,
                    16..=30 => 60,
                    _ => 0,
                }
            };
            if next == 0 {
                t.cancel();
            } else {
                t.start(next);
            }
            ui.set_sleep_running(t.is_running());
            ui.set_sleep_minutes(t.remaining_minutes() as i32);
        });
    }
    // Starting a scan, from the button or from the one at startup.
    //
    // `quiet` is the whole difference between them. The button belongs to
    // somebody who asked and is waiting: it opens the modal and lands on the
    // library when it finishes. The startup scan belongs to nobody — it runs
    // while the window is doing something else — so it takes over neither the
    // screen nor the tab. What it finds still reaches the library the same way.
    let start_scan: Rc<dyn Fn(&AppWindow, bool)> = {
        let (db, dbfile, scan_tx) = (db.clone(), dbfile.clone(), scan_tx.clone());
        let scan_cancel = scan_cancel.clone();
        let scan_quiet = scan_quiet.clone();
        let netui = netui.clone();
        Rc::new(move |ui: &AppWindow, quiet: bool| {
            // Network sources are indexed by their own worker, never walked.
            for s in netui.list_sources(&db) {
                netui.refresh_source(&s.id);
            }
            let folders: Vec<PathBuf> = db
                .get_monitored_folders()
                .unwrap_or_default()
                .into_iter()
                .map(|f| PathBuf::from(f.path))
                .filter(|f| !tunante_core::netroot::is_in_mirror(f))
                .collect();
            if folders.is_empty() {
                return;
            }
            scan_quiet.set(quiet);
            if !quiet {
                ui.set_scan_status(tunante_core::i18n::tr("Analizando…").into());
            }
            let (tx, dbfile) = (scan_tx.clone(), dbfile.clone());
            let cancel = scan_cancel.clone();
            cancel.store(false, std::sync::atomic::Ordering::Relaxed);
            std::thread::spawn(move || {
                // Whatever happens on this thread — a panic included — the
                // finish is reported, or the modal would sit there for ever.
                struct Finished(std::sync::mpsc::Sender<Option<(usize, usize, usize)>>);
                impl Drop for Finished {
                    fn drop(&mut self) {
                        let _ = self.0.send(None);
                    }
                }
                let _finished = Finished(tx.clone());
                let Ok(db) = Database::new(&dbfile) else {
                    return;
                };
                for folder in folders {
                    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    let _ = tunante_helper::scan::scan_folder_cancellable(&db, &folder, &probe_opts(&db), &cancel, |p| {
                        let _ = tx.send(Some((p.scanned, p.total, p.added)));
                    });
                }
            });
        })
    };
    {
        let start_scan = start_scan.clone();
        let weak = ui.as_weak();
        ui.on_rescan(move || {
            let Some(ui) = weak.upgrade() else { return };
            start_scan(&ui, false);
        });
    }
    // --- Bulk cover download: preview first, apply second, undo forever ----
    let bulk_plans_model = Rc::new(VecModel::from(Vec::<PlanRow>::new()));
    ui.set_bulk_plans(ModelRc::from(bulk_plans_model.clone()));
    let bulk_cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    ui.set_undo_covers_label(SharedString::from(tunante_core::i18n::tr(
        if db
            .get_setting("mini.last_cover_run")
            .ok()
            .flatten()
            .filter(|v| !v.is_empty())
            .is_some()
        {
            "disponible"
        } else {
            "nada que deshacer"
        },
    )));
    {
        let (db, tx, cancel) = (db.clone(), cover_tx.clone(), bulk_cancel.clone());
        let (plans, weak) = (bulk_plans_model.clone(), ui.as_weak());
        ui.on_descargar_caratulas(move || {
            let Some(ui) = weak.upgrade() else { return };
            // Unfiltered: a jingle too short for the lists still belongs to an
            // album whose cover is being fetched.
            let tracks = db.get_all_tracks_unfiltered().unwrap_or_default();
            if tracks.is_empty() {
                return;
            }
            cancel.store(false, std::sync::atomic::Ordering::SeqCst);
            plans.set_vec(Vec::new());
            ui.set_bulk_busy(true);
            ui.set_bulk_status(SharedString::from(tunante_core::i18n::tr("Preparando…")));
            ui.set_bulk_done(0);
            ui.set_bulk_total(0);
            ui.set_bulk_covering(true);
            spawn_bulk_covers(tx.clone(), tracks, cancel.clone(), true);
        });
    }
    {
        let (db, tx, cancel) = (db.clone(), cover_tx.clone(), bulk_cancel.clone());
        let weak = ui.as_weak();
        ui.on_bulk_apply(move || {
            let Some(ui) = weak.upgrade() else { return };
            let tracks = db.get_all_tracks_unfiltered().unwrap_or_default();
            cancel.store(false, std::sync::atomic::Ordering::SeqCst);
            ui.set_bulk_busy(true);
            ui.set_bulk_status(SharedString::from(tunante_core::i18n::tr("Descargando…")));
            spawn_bulk_covers(tx.clone(), tracks, cancel.clone(), false);
        });
    }
    {
        let cancel = bulk_cancel.clone();
        let weak = ui.as_weak();
        ui.on_bulk_cancelled(move || {
            let Some(ui) = weak.upgrade() else { return };
            // Closing the sheet is also the stop button: a run in flight sees
            // the flag at its next request.
            cancel.store(true, std::sync::atomic::Ordering::SeqCst);
            ui.set_bulk_covering(false);
        });
    }
    {
        let (db, dirty) = (db.clone(), std::sync::Arc::clone(&art_dirty));
        let weak = ui.as_weak();
        ui.on_undo_covers(move || {
            let Some(ui) = weak.upgrade() else { return };
            let Some(stamp) = db
                .get_setting("mini.last_cover_run")
                .ok()
                .flatten()
                .filter(|v| !v.is_empty())
                .and_then(|v| v.parse::<u64>().ok())
            else {
                return;
            };
            match tunante_art::folder::Manifest::undo(&tunante_art::cache::cache_dir(), stamp) {
                Ok(n) => {
                    let _ = db.set_setting("mini.last_cover_run", "");
                    ui.set_undo_covers_label(SharedString::from(
                        tunante_core::i18n::tr("{} borradas").replace("{}", &n.to_string()),
                    ));
                    dirty.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                Err(e) => {
                    ui.set_undo_covers_label(SharedString::from(format!(
                        "{}: {e}",
                        tunante_core::i18n::tr("falló")
                    )));
                }
            }
        });
    }

    {
        // Adding a folder later: the desktop opens the system's dialog, the
        // phone reuses the first-run browser rather than a second, subtly
        // different one.
        let (picker, refresh) = (picker.clone(), refresh_picker.clone());
        let tx = dialog_tx.clone();
        let weak = ui.as_weak();
        ui.on_add_folder(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_desktop() {
                filedialog::pick_folders(tunante_core::i18n::tr("Elige tus carpetas de música"), tx.clone());
                return;
            }
            picker.borrow_mut().chosen.clear();
            refresh();
            ui.set_setup_mode(true);
        });
    }
    // --- Global shortcuts (portal) --------------------------------------------
    //
    // The session is created lazily, on the first enable, because the first
    // BindShortcuts opens the desktop's own binding dialog. The forward flag
    // outlives toggles so re-enabling costs nothing.
    let shortcut_forward = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let shortcut_rx: Rc<RefCell<Option<std::sync::mpsc::Receiver<shortcuts::Msg>>>> =
        Rc::new(RefCell::new(None));
    {
        let enabled = db
            .get_setting("mini.global_shortcuts")
            .ok()
            .flatten()
            .map(|v| v == "true")
            .unwrap_or(false);
        ui.set_global_shortcuts_on(enabled);
        if enabled {
            // The portal needs the app to exist as a .desktop entry before
            // it will listen to it. Idempotent, so re-running is free.
            let _ = integrate::make_desktop_entry();
            shortcut_forward.store(true, std::sync::atomic::Ordering::Relaxed);
            *shortcut_rx.borrow_mut() = Some(shortcuts::spawn(shortcut_forward.clone()));
            ui.set_global_shortcuts_label(SharedString::from(tunante_core::i18n::tr("vinculando…")));
        } else {
            ui.set_global_shortcuts_label(SharedString::from(tunante_core::i18n::tr("no")));
        }
    }
    {
        let (db, weak) = (db.clone(), ui.as_weak());
        let (flag, rx_slot) = (shortcut_forward.clone(), shortcut_rx.clone());
        ui.on_toggle_global_shortcuts(move || {
            let Some(ui) = weak.upgrade() else { return };
            let enable = !ui.get_global_shortcuts_on();
            ui.set_global_shortcuts_on(enable);
            let _ = db.set_setting(
                "mini.global_shortcuts",
                if enable { "true" } else { "false" },
            );
            flag.store(enable, std::sync::atomic::Ordering::Relaxed);
            if enable {
                if rx_slot.borrow().is_none() {
                    let _ = integrate::make_desktop_entry();
                    *rx_slot.borrow_mut() = Some(shortcuts::spawn(flag.clone()));
                    ui.set_global_shortcuts_label(SharedString::from(tunante_core::i18n::tr("vinculando…")));
                } else {
                    ui.set_global_shortcuts_label(SharedString::from(tunante_core::i18n::tr("sí")));
                }
            } else {
                ui.set_global_shortcuts_label(SharedString::from(tunante_core::i18n::tr("no")));
            }
        });
    }

    // --- Mouse side buttons ---------------------------------------------------
    //
    // evdev readers behind a toggle (mini.mouse_buttons, off by default).
    // The stop flag is per-activation: toggling off abandons the old
    // generation of threads, toggling on starts a fresh one — which is also
    // how a mouse plugged in later gets noticed.
    let (button_tx, button_rx) = std::sync::mpsc::channel::<buttons::ButtonCmd>();
    let button_stop: Rc<RefCell<std::sync::Arc<std::sync::atomic::AtomicBool>>> =
        Rc::new(RefCell::new(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false))));
    let buttons_label = |n: usize| -> String {
        if n == 0 {
            tunante_core::i18n::tr("sin acceso (grupo input)")
        } else {
            tunante_core::i18n::tr("sí ({} dispositivos)").replace("{}", &n.to_string())
        }
    };
    {
        let enabled = db
            .get_setting("mini.mouse_buttons")
            .ok()
            .flatten()
            .map(|v| v == "true")
            .unwrap_or(false);
        ui.set_mouse_buttons_on(enabled);
        if enabled {
            let n = buttons::spawn(button_tx.clone(), button_stop.borrow().clone());
            ui.set_mouse_buttons_label(SharedString::from(buttons_label(n)));
        } else {
            ui.set_mouse_buttons_label(SharedString::from(tunante_core::i18n::tr("no")));
        }
    }
    {
        let (db, weak) = (db.clone(), ui.as_weak());
        let (stop, tx) = (button_stop.clone(), button_tx.clone());
        ui.on_toggle_mouse_buttons(move || {
            let Some(ui) = weak.upgrade() else { return };
            let enable = !ui.get_mouse_buttons_on();
            ui.set_mouse_buttons_on(enable);
            let _ = db.set_setting("mini.mouse_buttons", if enable { "true" } else { "false" });
            stop.borrow().store(true, std::sync::atomic::Ordering::Relaxed);
            if enable {
                let fresh = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                *stop.borrow_mut() = fresh.clone();
                let n = buttons::spawn(tx.clone(), fresh);
                ui.set_mouse_buttons_label(SharedString::from(buttons_label(n)));
            } else {
                ui.set_mouse_buttons_label(SharedString::from(tunante_core::i18n::tr("no")));
            }
        });
    }

    // --- Cover fit and cache ------------------------------------------------
    //
    // Five ways to sit a non-square cover in a square, under the desktop's
    // `cover_fit` key and with its five values.
    {
        let stored = db.get_setting("cover_fit").ok().flatten();
        let fit = cover_fit_from_key(stored.as_deref().unwrap_or("cover"));
        ui.set_cover_fit(fit);
        ui.set_cover_fit_label(SharedString::from(cover_fit_label(fit)));
    }
    {
        let (db, weak) = (db.clone(), ui.as_weak());
        ui.on_cycle_cover_fit(move || {
            let Some(ui) = weak.upgrade() else { return };
            let next = (ui.get_cover_fit() + 1) % 5;
            ui.set_cover_fit(next);
            ui.set_cover_fit_label(SharedString::from(cover_fit_label(next)));
            let _ = db.set_setting("cover_fit", cover_fit_key(next));
        });
    }
    ui.set_clear_cache_label(SharedString::from("🗑"));
    {
        let weak = ui.as_weak();
        ui.on_clear_cover_cache(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_clear_cache_label(SharedString::from(
                match tunante_art::cache::clear() {
                    Ok(n) => tunante_core::i18n::tr("{} fuera").replace("{}", &n.to_string()),
                    Err(e) => format!("{}: {e}", tunante_core::i18n::tr("falló")),
                },
            ));
        });
    }

    // --- Startup rating reconciliation ----------------------------------------
    //
    // The old desktop's pass, through the pipe instead of in-process: a
    // _ratings.m3u edited on another machine or a tag written by another
    // player wins by the same priority order, and the diff lands in the
    // database with library_dirty repainting everything.
    {
        let (dbfile, dirty) = (dbfile.clone(), library_dirty.clone());
        let order = db.get_setting("rating_source_priority").ok().flatten();
        // Ratings are imported for the whole library, not just what the
        // short-track setting lets through.
        let items: Vec<(i32, String, String)> = db
            .get_all_tracks_unfiltered()
            .unwrap_or_default()
            .into_iter()
            // Remote ratings live in the database; the mirror copy may be gone.
            .filter(|t| !netui::is_remote(&t.path))
            .map(|t| (t.rating, t.path, t.id))
            .collect();
        if !items.is_empty() {
            std::thread::spawn(move || {
                let started = std::time::Instant::now();
                let total = items.len();
                let by_path: std::collections::HashMap<&str, &str> = items
                    .iter()
                    .map(|(_, p, id)| (p.as_str(), id.as_str()))
                    .collect();
                let pairs: Vec<(i32, String)> =
                    items.iter().map(|(r, p, _)| (*r, p.clone())).collect();
                match tunante_helper::resolve_ratings(&pairs, order.as_deref()) {
                    Ok(diff) if diff.is_empty() => {
                        log::info!(
                            "ratings: {total} pistas revisadas en {:?}, nada que cambiar",
                            started.elapsed()
                        );
                    }
                    Ok(diff) => {
                        let Ok(db) = Database::new(&dbfile) else { return };
                        let mut n = 0;
                        for (rating, path) in &diff {
                            if let Some(id) = by_path.get(path.as_str()) {
                                if db.set_track_rating(id, *rating).is_ok() {
                                    n += 1;
                                }
                            }
                        }
                        log::info!(
                            "ratings: {n} de {total} actualizadas desde disco en {:?}",
                            started.elapsed()
                        );
                        dirty.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    Err(e) => log::warn!("ratings: la pasada falló: {e}"),
                }
            });
        }
    }

    // --- Loose files -------------------------------------------------------
    //
    // No file dialog of our own: kdialog or zenity, whichever this desktop
    // has, on a worker thread (a dialog can sit open for minutes). The picks
    // are probed with the library's own knobs and inserted like any scanned
    // track; the row's label is the whole report.
    let (loose_tx, loose_rx) = std::sync::mpsc::channel::<String>();
    ui.set_add_files_label(SharedString::from("＋"));
    let loose_model = Rc::new(VecModel::from(Vec::<LooseRow>::new()));
    ui.set_loose_files(ModelRc::from(loose_model.clone()));
    refresh_loose(&db, &loose_model);
    {
        let (db, dirty) = (db.clone(), library_dirty.clone());
        ui.on_loose_removed(move |file| {
            remove_loose(&db, Some(file.as_str()));
            dirty.store(true, std::sync::atomic::Ordering::Relaxed);
        });
    }
    {
        let (db, dirty) = (db.clone(), library_dirty.clone());
        ui.on_loose_cleared(move || {
            remove_loose(&db, None);
            dirty.store(true, std::sync::atomic::Ordering::Relaxed);
        });
    }
    {
        let (dbfile, dirty, shown) = (dbfile.clone(), library_dirty.clone(), dropped_tracks.clone());
        let tx = loose_tx.clone();
        let weak = ui.as_weak();
        ui.on_add_files(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_add_files_label(SharedString::from(tunante_core::i18n::tr("eligiendo…")));
            let (dbfile, dirty, tx, shown) = (dbfile.clone(), dirty.clone(), tx.clone(), shown.clone());
            std::thread::spawn(move || {
                let picked = pick_files();
                let paths: Vec<_> = picked
                    .iter()
                    .filter(|p| tunante_core::vgm_path::is_audio_file(std::path::Path::new(p)))
                    .collect();
                if picked.is_empty() {
                    let _ = tx.send("＋".to_string());
                    return;
                }
                if paths.is_empty() {
                    let _ = tx.send(tunante_core::i18n::tr("nada reconocible"));
                    return;
                }
                let Ok(db) = Database::new(&dbfile) else {
                    let _ = tx.send(tunante_core::i18n::tr("sin base de datos"));
                    return;
                };
                let files: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
                let added = tunante_helper::scan::add_files(&db, &files, &probe_opts(&db), |_| {})
                    .unwrap_or_default();
                let n = added.len();
                // Dirty first, as for a drop: the reveal must find the rows.
                dirty.store(true, std::sync::atomic::Ordering::Relaxed);
                if let Ok(mut a) = shown.lock() {
                    a.extend(added);
                }
                let _ = tx.send(tunante_core::i18n::tr("{} añadidas").replace("{}", &n.to_string()));
            });
        });
    }

    {
        let (db, weak, player) = (db.clone(), ui.as_weak(), player.clone());
        ui.on_cycle_loops(move || {
            let Some(ui) = weak.upgrade() else { return };
            // 1 → 2 → 3 → ∞(0) → 1. Two is the usual choice for a chiptune rip.
            let next = match ui.get_loop_count() {
                1 => 2,
                2 => 3,
                3 => 0,
                _ => 1,
            };
            ui.set_loop_count(next);
            let _ = db.set_setting("mini.loop_count", &next.to_string());
            if let Some(p) = player.borrow_mut().as_mut() {
                p.set_loop_settings(next.max(1) as u32, ui.get_fade_seconds() as u64 * 1000);
            }
        });
    }
    {
        let (db, weak, player) = (db.clone(), ui.as_weak(), player.clone());
        ui.on_cycle_fade(move || {
            let Some(ui) = weak.upgrade() else { return };
            let next = match ui.get_fade_seconds() {
                0 => 4,
                4 => 8,
                8 => 15,
                _ => 0,
            };
            ui.set_fade_seconds(next);
            let _ = db.set_setting("mini.fade_seconds", &next.to_string());
            if let Some(p) = player.borrow_mut().as_mut() {
                p.set_loop_settings(ui.get_loop_count().max(1) as u32, next as u64 * 1000);
            }
        });
    }

    // The audio-output row opens a picker (this callback is still named
    // cycle-output — the row triggers it — but clicking through a list of
    // devices one at a time was the thing to leave behind). The device list is
    // asked for fresh here, not cached: plugging headphones in is exactly the
    // moment this row gets used.
    {
        let (db, weak) = (db.clone(), ui.as_weak());
        ui.on_cycle_output(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut ring = vec!["system".to_string()];
            ring.extend(tunante_audio::list_output_devices());
            let current = db
                .get_setting("audio_output_device")
                .ok()
                .flatten()
                .unwrap_or_else(|| "system".to_string());
            let idx = ring.iter().position(|d| *d == current).unwrap_or(0);
            let labels: Vec<SharedString> =
                ring.iter().map(|d| SharedString::from(output_label(d))).collect();
            ui.set_output_options(ModelRc::from(Rc::new(VecModel::from(labels))));
            ui.set_output_current(idx as i32);
            ui.set_output_picking(true);
        });
    }
    {
        let (db, weak, player) = (db.clone(), ui.as_weak(), player.clone());
        ui.on_pick_output(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            let mut ring = vec!["system".to_string()];
            ring.extend(tunante_audio::list_output_devices());
            let next = ring
                .get(idx as usize)
                .cloned()
                .unwrap_or_else(|| "system".to_string());
            let sel = tunante_audio::OutputSelection::from_setting(&next);
            let _ = db.set_setting("audio_output_device", &sel.to_setting());
            if let Some(p) = player.borrow_mut().as_mut() {
                if let Err(e) = p.engine_mut().set_output_selection(sel) {
                    eprintln!("no se pudo cambiar la salida: {e}");
                }
            }
            ui.set_output_label(SharedString::from(output_label(&next)));
            ui.set_output_picking(false);
        });
    }
    ui.set_sidebar_width(
        db.get_setting("mini.sidebar_width")
            .ok()
            .flatten()
            .and_then(|v| v.parse::<i32>().ok())
            .map(|w| w.clamp(150, 500))
            .unwrap_or(210),
    );
    {
        let db = db.clone();
        ui.on_sidebar_resized(move |w| {
            let _ = db.set_setting("mini.sidebar_width", &w.clamp(150, 500).to_string());
        });
    }
    let tray_click: Rc<RefCell<String>> = Rc::new(RefCell::new(
        db.get_setting("tray_middle_click_action")
            .ok()
            .flatten()
            .unwrap_or_else(|| "toggle".to_string()),
    ));
    ui.set_tray_click_label(SharedString::from(tray_click_label(&tray_click.borrow())));
    {
        let (db, weak, click) = (db.clone(), ui.as_weak(), tray_click.clone());
        ui.on_cycle_tray_click(move || {
            let Some(ui) = weak.upgrade() else { return };
            let next = match click.borrow().as_str() {
                "toggle" => "play_pause",
                "play_pause" => "stop",
                "stop" => "next_track",
                "next_track" => "next_track_with_fade",
                _ => "toggle",
            }
            .to_string();
            let _ = db.set_setting("tray_middle_click_action", &next);
            ui.set_tray_click_label(SharedString::from(tray_click_label(&next)));
            *click.borrow_mut() = next;
        });
    }
    {
        let (db, weak) = (db.clone(), ui.as_weak());
        let style = Rc::new(std::cell::Cell::new(tray_style));
        ui.on_cycle_tray_style(move || {
            let Some(ui) = weak.upgrade() else { return };
            let next = (style.get() + 1) % 3;
            style.set(next);
            let _ = db.set_setting(
                "tray_icon_style",
                match next {
                    1 => "symbolic",
                    2 => "logo",
                    _ => "system",
                },
            );
            tray::set_style(next);
            ui.set_tray_style_label(SharedString::from(tray_style_label(next)));
        });
    }
    {
        let (db, weak) = (db.clone(), ui.as_weak());
        let theme_mode = theme_mode.clone();
        ui.on_cycle_theme(move || {
            let Some(ui) = weak.upgrade() else { return };
            let next = (theme_mode.get() + 1) % 3;
            theme_mode.set(next);
            let _ = db.set_setting(
                "theme",
                match next {
                    1 => "light",
                    2 => "system",
                    _ => "dark",
                },
            );
            let dark = match next {
                1 => false,
                2 => theme_watch::prefers_dark().unwrap_or(true),
                _ => true,
            };
            ui.global::<Theme>().set_dark(dark);
            ui.set_theme_label(SharedString::from(theme_mode_label(next)));
            ui.set_theme_mode(next as i32);
        });
    }
    {
        let (db, weak) = (db.clone(), ui.as_weak());
        let theme_mode = theme_mode.clone();
        ui.on_set_theme(move |mode| {
            let Some(ui) = weak.upgrade() else { return };
            let mode = mode.clamp(0, 2) as u8;
            theme_mode.set(mode);
            let _ = db.set_setting(
                "theme",
                match mode { 1 => "light", 2 => "system", _ => "dark" },
            );
            let dark = match mode {
                1 => false,
                2 => theme_watch::prefers_dark().unwrap_or(true),
                _ => true,
            };
            ui.global::<Theme>().set_dark(dark);
            ui.set_theme_label(SharedString::from(theme_mode_label(mode)));
            ui.set_theme_mode(mode as i32);
        });
    }
    {
        let (db, weak) = (db.clone(), ui.as_weak());
        ui.on_cycle_language(move || {
            let Some(ui) = weak.upgrade() else { return };
            // Next language in the ring; "" (system) is the first entry, so a
            // fresh install lands there. Applied live — Slint re-renders the
            // @tr strings — and saved so it survives a restart. Strings set from
            // Rust (the column headers, the tray menu) update on next launch.
            let cur = db.get_setting("language").ok().flatten().unwrap_or_default();
            let idx = UI_LANGS.iter().position(|(c, _)| *c == cur).unwrap_or(0);
            let next = UI_LANGS[(idx + 1) % UI_LANGS.len()].0;
            let _ = db.set_setting("language", next);
            apply_language(next);
            ui.set_language_label(SharedString::from(language_label(next)));
        });
    }
    {
        let (db, weak, player) = (db.clone(), ui.as_weak(), player.clone());
        let (tree_s, views_s) = (tree.clone(), views.clone());
        let (st_s, model_s, consoles_s) =
            (table_state.clone(), table_model.clone(), consoles_side.clone());
        ui.on_cycle_short_filter(move || {
            let Some(ui) = weak.upgrade() else { return };
            // desactivado → 5 → 10 → … → 60 → desactivado, in 5 s steps.
            let cur = ui.get_short_filter_secs();
            let next = if cur >= 60 { 0 } else { cur + 5 };
            ui.set_short_filter_secs(next);
            let _ = db.set_setting("mini.short_filter_secs", &next.to_string());
            if let Some(p) = player.borrow_mut().as_mut() {
                p.set_short_filter(next as i64 * 1000);
            }
            // The lists are all built from caches that were filled under the
            // old threshold, so changing it has to throw them away. Without
            // this the setting only took effect on the next launch, which is
            // indistinguishable from it not working.
            db.set_hide_shorter_than_ms(next as i64 * 1000);
            tree_s.borrow().invalidate();
            refresh_counts(&db, &ui);
            refresh_sidebar_consoles(&db, &tree_s, &consoles_s);
            refresh_library(&ui, &tree_s, &db, &views_s);
            let mut st = st_s.borrow_mut();
            if st.built {
                st.all = db.get_all_tracks().unwrap_or_default();
                rebuild_table(&mut st, &model_s);
            }
        });
    }

    {
        let (db, weak, player) = (db.clone(), ui.as_weak(), player.clone());
        ui.on_toggle_continue_queue(move || {
            let Some(ui) = weak.upgrade() else { return };
            let next = !ui.get_continue_queue();
            ui.set_continue_queue(next);
            let _ = db.set_setting("continue_from_queue", if next { "true" } else { "false" });
            if let Some(p) = player.borrow_mut().as_mut() {
                p.set_continue_from_queue(next);
            }
        });
    }
    ui.set_resume_on_open(
        db.get_setting("resume_playback_on_open")
            .ok()
            .flatten()
            .map(|v| v == "true")
            .unwrap_or(false),
    );
    {
        let (db, weak) = (db.clone(), ui.as_weak());
        ui.on_toggle_resume_on_open(move || {
            let Some(ui) = weak.upgrade() else { return };
            let next = !ui.get_resume_on_open();
            ui.set_resume_on_open(next);
            let _ = db.set_setting("resume_playback_on_open", if next { "true" } else { "false" });
        });
    }
    ui.set_resume_max_hours(tunante_core::session::resume_max_hours(&db) as i32);
    {
        let (db, weak) = (db.clone(), ui.as_weak());
        ui.on_cycle_resume_hours(move || {
            let Some(ui) = weak.upgrade() else { return };
            // 3 → 6 → 12 → 24 → siempre (0) → 3.
            let next = match ui.get_resume_max_hours() { 3 => 6, 6 => 12, 12 => 24, 24 => 0, _ => 3 };
            ui.set_resume_max_hours(next);
            let _ = db.set_setting(tunante_core::session::KEY_RESUME_MAX_HOURS, &next.to_string());
        });
    }
    {
        let (db, weak) = (db.clone(), ui.as_weak());
        ui.on_cycle_loop_max(move || {
            let Some(ui) = weak.upgrade() else { return };
            // predeterminado → 2 → 3 → 5 → 8 min. Applies from the next scan;
            // existing rows keep the durations they were sealed with.
            let next = match ui.get_loop_max_mins() {
                0 => 2,
                2 => 3,
                3 => 5,
                5 => 8,
                _ => 0,
            };
            ui.set_loop_max_mins(next);
            let _ = db.set_setting("loop_max_seconds", &(next * 60).to_string());
        });
    }
    {
        let get_bool = |k: &str, def: bool| {
            db.get_setting(k)
                .ok()
                .flatten()
                .map(|v| v == "true")
                .unwrap_or(def)
        };
        ui.set_auto_covers(get_bool("auto_download_cover_art", false));
        ui.set_covers_in_folder(get_bool("store_covers_in_folder", false));
        ui.set_titlebar_track(get_bool("show_track_in_titlebar", true));
        ui.set_show_faved(get_bool("show_faved", true));
        ui.set_show_folders(get_bool("show_folders_list", true));
        ui.set_show_playlists(get_bool("show_playlists", true));
    }
    // Four section toggles, one shape.
    macro_rules! sidebar_toggle {
        ($on:ident, $get:ident, $set:ident, $key:literal) => {{
            let (db, weak) = (db.clone(), ui.as_weak());
            ui.$on(move || {
                let Some(ui) = weak.upgrade() else { return };
                let next = !ui.$get();
                ui.$set(next);
                let _ = db.set_setting($key, if next { "true" } else { "false" });
            });
        }};
    }
    // The sidebar's sections in the user's order. Unknown or missing keys
    // fall back to the default order, so a stale setting cannot lose one.
    {
        const KEYS: [&str; 4] = ["library", "folders", "consoles", "playlists"];
        let saved = db.get_setting("sidebar_order").ok().flatten().unwrap_or_default();
        let mut order: Vec<&str> = saved.split(',').filter(|k| KEYS.contains(k)).collect();
        for k in KEYS {
            if !order.contains(&k) {
                order.push(k);
            }
        }
        let model = Rc::new(VecModel::from(order.iter().map(|k| SharedString::from(*k)).collect::<Vec<_>>()));
        ui.set_sidebar_order(ModelRc::from(model.clone()));
        let db = db.clone();
        ui.on_sidebar_section_moved(move |from, to| {
            let n = model.row_count();
            let (from, to) = (from.max(0) as usize, to.max(0) as usize);
            if from >= n || to >= n || from == to {
                return;
            }
            let mut v: Vec<SharedString> = (0..n).filter_map(|i| model.row_data(i)).collect();
            let k = v.remove(from);
            v.insert(to, k);
            let _ = db.set_setting("sidebar_order", &v.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(","));
            model.set_vec(v);
        });
    }
    sidebar_toggle!(on_toggle_show_faved, get_show_faved, set_show_faved, "show_faved");
    sidebar_toggle!(on_toggle_show_folders, get_show_folders, set_show_folders, "show_folders_list");
    sidebar_toggle!(on_toggle_show_playlists, get_show_playlists, set_show_playlists, "show_playlists");
    ui.set_show_consoles(get_bool_setting(&db, "show_consoles", true));
    ui.set_show_files(get_bool_setting(&db, "show_files_browser", true));
    sidebar_toggle!(on_toggle_show_consoles, get_show_consoles, set_show_consoles, "show_consoles");
    sidebar_toggle!(on_toggle_show_files, get_show_files, set_show_files, "show_files_browser");
    // The five "Biblioteca" mode entries — each hideable from Apariencia.
    // Árbol reuses show_files above; these are the other four.
    ui.set_show_discos(get_bool_setting(&db, "lib_show_discos", true));
    ui.set_show_consoles_view(get_bool_setting(&db, "lib_show_consoles", true));
    ui.set_show_juegos(get_bool_setting(&db, "lib_show_juegos", true));
    ui.set_show_artistas(get_bool_setting(&db, "lib_show_artistas", true));
    ui.set_show_listas_view(get_bool_setting(&db, "lib_show_listas", true));
    sidebar_toggle!(on_toggle_show_discos, get_show_discos, set_show_discos, "lib_show_discos");
    sidebar_toggle!(on_toggle_show_consoles_view, get_show_consoles_view, set_show_consoles_view, "lib_show_consoles");
    sidebar_toggle!(on_toggle_show_juegos, get_show_juegos, set_show_juegos, "lib_show_juegos");
    sidebar_toggle!(on_toggle_show_artistas, get_show_artistas, set_show_artistas, "lib_show_artistas");
    sidebar_toggle!(on_toggle_show_listas_view, get_show_listas_view, set_show_listas_view, "lib_show_listas");
    ui.set_auto_update(get_bool_setting(&db, "auto_update_on_startup", false));
    ui.set_ask_update(get_bool_setting(&db, "ask_updates_on_startup", true));
    {
        let (db, weak) = (db.clone(), ui.as_weak());
        ui.on_toggle_auto_update(move || {
            let Some(ui) = weak.upgrade() else { return };
            let next = !ui.get_auto_update();
            ui.set_auto_update(next);
            let _ = db.set_setting("auto_update_on_startup", if next { "true" } else { "false" });
        });
    }
    {
        let (db, weak) = (db.clone(), ui.as_weak());
        ui.on_toggle_ask_update(move || {
            let Some(ui) = weak.upgrade() else { return };
            let next = !ui.get_ask_update();
            ui.set_ask_update(next);
            ui.set_check_updates(next);
            let _ = db.set_setting("ask_updates_on_startup", if next { "true" } else { "false" });
        });
    }
    // Cap the endless-track limit over declared lengths too.
    // Off by default: it changes what opening the app does, and that is a
    // decision to make on purpose rather than to inherit from an update.
    ui.set_scan_on_startup(get_bool_setting(&db, "scan_on_startup", false));
    {
        let (db, weak) = (db.clone(), ui.as_weak());
        ui.on_toggle_scan_on_startup(move || {
            let Some(ui) = weak.upgrade() else { return };
            let next = !ui.get_scan_on_startup();
            ui.set_scan_on_startup(next);
            let _ = db.set_setting("scan_on_startup", if next { "true" } else { "false" });
        });
    }
    ui.set_caps_all(get_bool_setting(&db, "loop_max_caps_all", false));
    {
        let (db, weak) = (db.clone(), ui.as_weak());
        ui.on_toggle_caps_all(move || {
            let Some(ui) = weak.upgrade() else { return };
            let next = !ui.get_caps_all();
            ui.set_caps_all(next);
            let _ = db.set_setting("loop_max_caps_all", if next { "true" } else { "false" });
        });
    }
    {
        let (cfg, db, player, weak) =
            (dsp_config.clone(), db.clone(), player.clone(), ui.as_weak());
        ui.on_reset_dsp(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut c = cfg.borrow_mut();
            *c = tunante_core::dsp::DspConfig::default();
            push_dsp_ui(&ui, &c);
            ui.set_dsp_status(SharedString::from(dsp_status(&c)));
            store_dsp(&db, &player, &c);
        });
    }

    // --- In-app shortcuts ----------------------------------------------------
    //
    // The old Shortcuts tab's soul: every action records whatever combo the
    // user presses next. Bindings live one per setting (shortcut.<id>), the
    // map inverts them for dispatch, and the shell-level FocusScope hands
    // every unclaimed key through shortcut-key below.
    let shortcut_rows = Rc::new(VecModel::from(Vec::<ShortcutRow>::new()));
    ui.set_shortcut_rows(ModelRc::from(shortcut_rows.clone()));
    let shortcut_capturing: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let shortcut_map: Rc<RefCell<std::collections::HashMap<String, String>>> =
        Rc::new(RefCell::new(std::collections::HashMap::new()));
    let rebuild_shortcuts = {
        let (db, rows, map, capturing) = (
            db.clone(),
            shortcut_rows.clone(),
            shortcut_map.clone(),
            shortcut_capturing.clone(),
        );
        Rc::new(move || {
            let mut m = map.borrow_mut();
            m.clear();
            let capturing = capturing.borrow();
            rows.set_vec(
                SHORTCUT_ACTIONS
                    .iter()
                    .map(|(id, label)| {
                        let key = db
                            .get_setting(&format!("shortcut.{id}"))
                            .ok()
                            .flatten()
                            .unwrap_or_default();
                        if !key.is_empty() {
                            m.insert(key.clone(), id.to_string());
                        }
                        ShortcutRow {
                            id: SharedString::from(*id),
                            label: SharedString::from(tunante_core::i18n::tr(label)),
                            key: SharedString::from(
                                if capturing.as_deref() == Some(*id) {
                                    tunante_core::i18n::tr("pulsa una tecla…")
                                } else {
                                    tr_shortcut_key(&key)
                                },
                            ),
                        }
                    })
                    .collect::<Vec<_>>(),
            );
        })
    };
    rebuild_shortcuts();
    {
        let (db, rebuild) = (db.clone(), rebuild_shortcuts.clone());
        ui.on_reset_shortcuts(move || {
            for (id, _) in SHORTCUT_ACTIONS {
                let _ = db.set_setting(&format!("shortcut.{id}"), "");
            }
            rebuild();
        });
    }
    {
        let (capturing, rebuild) = (shortcut_capturing.clone(), rebuild_shortcuts.clone());
        ui.on_shortcut_capture(move |id| {
            *capturing.borrow_mut() = Some(id.to_string());
            rebuild();
        });
    }
    {
        let (db, capturing, map, rebuild) = (
            db.clone(),
            shortcut_capturing.clone(),
            shortcut_map.clone(),
            rebuild_shortcuts.clone(),
        );
        let (player, weak) = (player.clone(), ui.as_weak());
        ui.on_shortcut_key(move |text, ctrl, alt, shift| {
            let Some(ui) = weak.upgrade() else { return false };
            // Recording: the next key becomes the binding. Escape cancels,
            // Supr/Backspace unbinds.
            let armed = capturing.borrow().clone();
            if let Some(id) = armed {
                let c = text.chars().next().unwrap_or('\0');
                if c == '\u{1b}' {
                    *capturing.borrow_mut() = None;
                    rebuild();
                    return true;
                }
                if c == '\u{7f}' || c == '\u{8}' {
                    let _ = db.set_setting(&format!("shortcut.{id}"), "");
                    *capturing.borrow_mut() = None;
                    rebuild();
                    return true;
                }
                let Some(combo) = shortcut_combo(&text, ctrl, alt, shift) else {
                    return true;
                };
                let _ = db.set_setting(&format!("shortcut.{id}"), &combo);
                *capturing.borrow_mut() = None;
                rebuild();
                return true;
            }
            let Some(combo) = shortcut_combo(&text, ctrl, alt, shift) else {
                return false;
            };
            // Ctrl+P is the house key, not a binding: Ajustes, like the old
            // desktop.
            if combo == "Ctrl+P" {
                ui.set_open_settings_tick(ui.get_open_settings_tick() + 1);
                return true;
            }
            let action = map.borrow().get(&combo).cloned();
            let Some(action) = action else { return false };
            run_action_by_id(&ui, &player, &action)
        });
    }

    // Per-button mouse action, the old Shortcuts tab's mouse binds, inverted
    // to one row per physical button.
    let mouse_action_label = |a: &str| -> String {
        tunante_core::i18n::tr(match a {
            "none" => "nada",
            "play_pause" => "reproducir/pausa",
            "stop" => "parar",
            "prev_track" => "anterior",
            "next_track" => "siguiente",
            "volume_up" => "subir volumen",
            "volume_down" => "bajar volumen",
            "mute" => "silenciar",
            "toggle_shuffle" => "aleatorio",
            "cycle_repeat" => "repetir",
            "focus_search" => "buscar",
            _ => "anterior",
        })
    };
    // The desktop dialog's drop-down for the mouse buttons: every action, named
    // by the same closure.
    ui.set_mouse_action_options(ModelRc::from(Rc::new(VecModel::from(
        ["none", "prev_track", "next_track", "play_pause", "stop", "volume_up", "volume_down", "mute",
         "toggle_shuffle", "cycle_repeat", "focus_search"]
            .iter()
            .map(|k| SharedString::from(mouse_action_label(k)))
            .collect::<Vec<_>>(),
    ))));
    let mouse_default = |btn: &str| match btn {
        "forward" | "extra" => "next_track",
        _ => "prev_track",
    };
    {
        let refresh = {
            let db = db.clone();
            let weak = ui.as_weak();
            move || {
                let Some(ui) = weak.upgrade() else { return };
                for (btn, setter) in [
                    ("back", 0u8),
                    ("forward", 1),
                    ("side", 2),
                    ("extra", 3),
                ] {
                    let a = db
                        .get_setting(&format!("mouse.{btn}"))
                        .ok()
                        .flatten()
                        .unwrap_or_else(|| mouse_default(btn).to_string());
                    let label = SharedString::from(mouse_action_label(&a));
                    match setter {
                        0 => ui.set_mouse_back_label(label),
                        1 => ui.set_mouse_forward_label(label),
                        2 => ui.set_mouse_side_label(label),
                        _ => ui.set_mouse_extra_label(label),
                    }
                }
            }
        };
        refresh();
        let (db, weak) = (db.clone(), ui.as_weak());
        ui.on_cycle_mouse_action(move |btn| {
            let Some(ui) = weak.upgrade() else { return };
            let btn = btn.to_string();
            let order = [
                "none", "prev_track", "next_track", "play_pause", "stop",
                "volume_up", "volume_down", "mute", "toggle_shuffle",
                "cycle_repeat", "focus_search",
            ];
            let cur = db
                .get_setting(&format!("mouse.{btn}"))
                .ok()
                .flatten()
                .unwrap_or_else(|| mouse_default(&btn).to_string());
            let idx = order.iter().position(|a| *a == cur).unwrap_or(0);
            let next = order[(idx + 1) % order.len()];
            let _ = db.set_setting(&format!("mouse.{btn}"), next);
            let label = SharedString::from(mouse_action_label(next));
            match btn.as_str() {
                "back" => ui.set_mouse_back_label(label),
                "forward" => ui.set_mouse_forward_label(label),
                "side" => ui.set_mouse_side_label(label),
                _ => ui.set_mouse_extra_label(label),
            }
        });
    }

    // The version alone. A dev build — no TUNANTE_VERSION at compile time —
    // says so, instead of passing itself off as the release it was built from.
    ui.set_about_label(SharedString::from(format!(
        "v{}{}",
        update::CURRENT_VERSION,
        if update::IS_RELEASE { "" } else { " (dev)" }
    )));
    ui.on_open_repo(|| {
        let _ = std::process::Command::new("xdg-open")
            .arg("https://github.com/jjolmo/tunante")
            .spawn();
    });
    {
        let (db, weak) = (db.clone(), ui.as_weak());
        ui.on_toggle_auto_covers(move || {
            let Some(ui) = weak.upgrade() else { return };
            let next = !ui.get_auto_covers();
            ui.set_auto_covers(next);
            let _ = db.set_setting("auto_download_cover_art", if next { "true" } else { "false" });
        });
    }
    {
        let (db, weak) = (db.clone(), ui.as_weak());
        ui.on_toggle_covers_in_folder(move || {
            let Some(ui) = weak.upgrade() else { return };
            let next = !ui.get_covers_in_folder();
            ui.set_covers_in_folder(next);
            let _ = db.set_setting("store_covers_in_folder", if next { "true" } else { "false" });
        });
    }
    {
        let (db, weak) = (db.clone(), ui.as_weak());
        ui.on_toggle_titlebar_track(move || {
            let Some(ui) = weak.upgrade() else { return };
            let next = !ui.get_titlebar_track();
            ui.set_titlebar_track(next);
            let _ = db.set_setting("show_track_in_titlebar", if next { "true" } else { "false" });
            if !next {
                ui.set_window_title(SharedString::new());
            }
        });
    }
    ui.set_album_game_label(SharedString::from(tunante_core::i18n::tr(
        if table_state.borrow().album_game_prefers_game { "el juego" } else { "el álbum" },
    )));
    {
        let (db, st, model) = (db.clone(), table_state.clone(), table_model.clone());
        let weak = ui.as_weak();
        ui.on_toggle_album_game(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut st = st.borrow_mut();
            st.album_game_prefers_game = !st.album_game_prefers_game;
            let _ = db.set_setting(
                "album_game_prefers",
                if st.album_game_prefers_game { "game" } else { "album" },
            );
            ui.set_album_game_label(SharedString::from(tunante_core::i18n::tr(
                if st.album_game_prefers_game { "el juego" } else { "el álbum" },
            )));
            if st.built {
                rebuild_table(&mut st, &model);
            }
        });
    }
    {
        let (db, st, model) = (db.clone(), table_state.clone(), table_model.clone());
        let weak = ui.as_weak();
        ui.on_set_star_display_mode(move |mode| {
            let Some(ui) = weak.upgrade() else { return };
            let mut st = st.borrow_mut();
            st.star_mode = mode;
            ui.set_star_display_mode(mode);
            let _ = db.set_setting("star_display_mode", &mode.to_string());
            if st.built {
                rebuild_table(&mut st, &model);
            }
            // The transport's stars follow the same mode at once.
            ui.set_now_stars(SharedString::from(stars_for_mode(ui.get_now_rating(), mode)));
        });
    }
    {
        let stored = db
            .get_setting("vgm_loop_count")
            .ok()
            .flatten()
            .and_then(|v| v.parse::<f64>().ok());
        ui.set_vgm_loops_label(SharedString::from(vgm_loops_label(stored)));
    }
    {
        let (db, weak, player) = (db.clone(), ui.as_weak(), player.clone());
        ui.on_cycle_vgm_loops(move || {
            let Some(ui) = weak.upgrade() else { return };
            let current = db
                .get_setting("vgm_loop_count")
                .ok()
                .flatten()
                .and_then(|v| v.parse::<f64>().ok());
            // predet. → 1 → 2 → 3 → 5 → 10 → predet.
            let next = match current.map(|v| v as i64) {
                None => Some(1.0),
                Some(1) => Some(2.0),
                Some(2) => Some(3.0),
                Some(3) => Some(5.0),
                Some(5) => Some(10.0),
                _ => None,
            };
            let _ = db.set_setting(
                "vgm_loop_count",
                &next.map(|v| v.to_string()).unwrap_or_default(),
            );
            if let (Some(p), Some(v)) = (player.borrow_mut().as_mut(), next) {
                p.engine_mut().set_vgm_loop_count(v);
            }
            ui.set_vgm_loops_label(SharedString::from(vgm_loops_label(next)));
        });
    }
    {
        let (db, weak) = (db.clone(), ui.as_weak());
        ui.on_toggle_slow_scan(move || {
            let Some(ui) = weak.upgrade() else { return };
            let slow = !ui.get_slow_scan();
            ui.set_slow_scan(slow);
            let _ = db.set_setting("fast_scan", if slow { "false" } else { "true" });
        });
    }
    {
        let (db, weak, player) = (db.clone(), ui.as_weak(), player.clone());
        ui.on_cycle_crossfade(move || {
            let Some(ui) = weak.upgrade() else { return };
            // desactivado → 2 → 4 → 8 → desactivado, total de la transición.
            let next = match ui.get_crossfade_secs() {
                0 => 2,
                2 => 4,
                4 => 8,
                _ => 0,
            };
            ui.set_crossfade_secs(next);
            let _ = db.set_setting(
                "fade_on_track_change",
                if next > 0 { "true" } else { "false" },
            );
            if next > 0 {
                let _ = db.set_setting("fade_seconds", &next.to_string());
            }
            if let Some(p) = player.borrow_mut().as_mut() {
                let engine = p.engine_mut();
                engine.set_fade_on_track_change(next > 0);
                if next > 0 {
                    engine.set_fade_seconds(next as f32);
                }
            }
        });
    }

    // Close-to-tray: the close button hides instead of quitting, so the
    // tray's Mostrar/Ocultar (and its left-click on KDE) becomes the way
    // back. Off by default — surprising quits are worse than surprising
    // survivals, but only just.
    let close_to_tray = Rc::new(std::cell::Cell::new(
        db.get_setting("close_to_tray")
            .ok()
            .flatten()
            .map(|v| v == "true")
            .unwrap_or(false),
    ));
    ui.set_close_to_tray(close_to_tray.get());
    // The tray is a StatusNotifierItem over D-Bus: Linux only. Elsewhere the
    // rows that configure it would configure nothing.
    ui.set_has_tray(cfg!(all(any(target_os = "linux", target_os = "macos", target_os = "windows"), feature = "tray")));
    {
        let flag = close_to_tray.clone();
        ui.window().on_close_requested(move || {
            // Only hide to the tray if there IS a tray: no icon means no way
            // back, so without one the close button quits, as it always did.
            if cfg!(all(any(target_os = "linux", target_os = "macos", target_os = "windows"), feature = "tray")) && show_in_tray && flag.get() {
                slint::CloseRequestResponse::HideWindow
            } else {
                let _ = slint::quit_event_loop();
                slint::CloseRequestResponse::HideWindow
            }
        });
    }
    {
        let (db, weak) = (db.clone(), ui.as_weak());
        let flag = close_to_tray.clone();
        ui.on_toggle_close_to_tray(move || {
            let Some(ui) = weak.upgrade() else { return };
            let next = !flag.get();
            flag.set(next);
            ui.set_close_to_tray(next);
            let _ = db.set_setting("close_to_tray", if next { "true" } else { "false" });
        });
    }
    {
        let (db, weak) = (db.clone(), ui.as_weak());
        ui.on_toggle_show_in_tray(move || {
            let Some(ui) = weak.upgrade() else { return };
            let next = !ui.get_show_in_tray();
            ui.set_show_in_tray(next);
            let _ = db.set_setting("show_in_tray", if next { "true" } else { "false" });
        });
    }

    let log_model = Rc::new(VecModel::from(Vec::<SharedString>::new()));
    ui.set_log_lines(ModelRc::from(log_model.clone()));
    // 0 todo · 1 error · 2 aviso · 3 info; the filter is a plain substring,
    // both applied at refresh time so the ring itself stays raw.
    let log_level = Rc::new(std::cell::Cell::new(0u8));
    let log_filter: Rc<RefCell<String>> = Rc::new(RefCell::new(String::new()));
    fn log_level_label(l: u8) -> String {
        tunante_core::i18n::tr(match l {
            1 => "solo error",
            2 => "aviso+",
            _ => "todo",
        })
    }
    fn refresh_log(
        model: &VecModel<SharedString>,
        level: u8,
        filter: &str,
    ) {
        let needle = filter.to_lowercase();
        model.set_vec(
            debuglog::lines()
                .into_iter()
                .filter(|l| match level {
                    1 => l.starts_with("[ERROR]"),
                    2 => l.starts_with("[ERROR]") || l.starts_with("[WARN]"),
                    _ => true,
                })
                .filter(|l| needle.is_empty() || l.to_lowercase().contains(&needle))
                .map(SharedString::from)
                .collect::<Vec<_>>(),
        );
    }
    {
        let (model, level, filter) = (log_model.clone(), log_level.clone(), log_filter.clone());
        let weak = ui.as_weak();
        ui.on_show_log(move || {
            let Some(ui) = weak.upgrade() else { return };
            refresh_log(&model, level.get(), &filter.borrow());
            ui.set_showing_log(true);
        });
    }
    {
        let (model, level, filter) = (log_model.clone(), log_level.clone(), log_filter.clone());
        let weak = ui.as_weak();
        ui.on_cycle_log_level(move || {
            let Some(ui) = weak.upgrade() else { return };
            let next = (level.get() + 1) % 3;
            level.set(next);
            ui.set_log_level_label(SharedString::from(log_level_label(next)));
            refresh_log(&model, next, &filter.borrow());
        });
    }
    {
        let (model, level, filter) = (log_model.clone(), log_level.clone(), log_filter.clone());
        ui.on_log_filter_changed(move |t| {
            *filter.borrow_mut() = t.to_string();
            refresh_log(&model, level.get(), &filter.borrow());
        });
    }
    {
        let (model, level, filter) = (log_model.clone(), log_level.clone(), log_filter.clone());
        ui.on_clear_log(move || {
            debuglog::clear();
            refresh_log(&model, level.get(), &filter.borrow());
        });
    }
    {
        let model = log_model.clone();
        ui.on_copy_log(move || {
            let text: String = (0..model.row_count())
                .filter_map(|i| model.row_data(i))
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
                .join("\n");
            // wl-copy on Wayland, xclip as the fallback; both read stdin.
            std::thread::spawn(move || {
                use std::io::Write;
                let try_cmd = |cmd: &str, args: &[&str]| -> bool {
                    std::process::Command::new(cmd)
                        .args(args)
                        .stdin(std::process::Stdio::piped())
                        .spawn()
                        .ok()
                        .and_then(|mut c| {
                            c.stdin.take()?.write_all(text.as_bytes()).ok()?;
                            c.wait().ok()
                        })
                        .is_some()
                };
                if !try_cmd("wl-copy", &[]) {
                    let _ = try_cmd("xclip", &["-selection", "clipboard"]);
                }
            });
        });
    }

    // --- Self-update -----------------------------------------------------
    //
    // Two taps: one asks GitHub, one installs what it offered. The row's text
    // is the whole state machine, and the workers report through a channel
    // the timer drains like every other background job here.
    let badge_fp: Rc<RefCell<String>> = Rc::new(RefCell::new(String::new()));
    let (update_tx, update_rx) = std::sync::mpsc::channel::<update::UpdateMsg>();
    let update_pending: Rc<RefCell<Option<(String, String)>>> = Rc::new(RefCell::new(None));
    ui.set_update_status(SharedString::from(
        tunante_core::i18n::tr("v{} — toca para comprobar").replace("{}", update::CURRENT_VERSION),
    ));
    // A tapped check must show everything; only the silent startup check
    // honours the skipped version.
    let update_manual = Rc::new(std::cell::Cell::new(false));
    let update_skipped: Option<String> = db.get_setting("update.skip_version").ok().flatten();
    // No query to GitHub when the user wants neither to be told nor to be
    // auto-updated: the check exists only to feed one of those two.
    if update::CAN_SELF_UPDATE
        && update::IS_RELEASE
        && (get_bool_setting(&db, "ask_updates_on_startup", true)
            || get_bool_setting(&db, "auto_update_on_startup", false))
    {
        update::spawn_check(update_tx.clone());
    }
    {
        let (pending, tx) = (update_pending.clone(), update_tx.clone());
        let (weak, manual) = (ui.as_weak(), update_manual.clone());
        ui.on_check_update(move || {
            let Some(ui) = weak.upgrade() else { return };
            // A dev build must not swap itself for a release: the binary under
            // it is somebody's working tree, and the next `cargo build` would
            // undo the install anyway. The startup check already skips these
            // (see `update::IS_RELEASE`); the button used to go ahead and
            // download over the build it was launched from.
            if !update::IS_RELEASE {
                ui.set_update_status(SharedString::from(tunante_core::i18n::tr(
                    "build de desarrollo: no se actualiza sola",
                )));
                return;
            }
            let offered = pending.borrow_mut().take();
            match offered {
                Some((version, url)) => {
                    ui.set_update_skippable(false);
                    ui.set_update_available(SharedString::new());
                    ui.set_update_working(true);
                    ui.set_update_note(SharedString::from(
                        tunante_core::i18n::tr("Descargando v{}…").replace("{}", &version),
                    ));
                    ui.set_update_status(SharedString::from(
                        tunante_core::i18n::tr("Descargando v{}…").replace("{}", &version),
                    ));
                    update::spawn_install(tx.clone(), version, url);
                }
                None => {
                    manual.set(true);
                    ui.set_update_status(SharedString::from(tunante_core::i18n::tr("Comprobando…")));
                    update::spawn_check(tx.clone());
                }
            }
        });
    }

    // Restart into the version that was just swapped in.
    //
    // The same move `on_reset_app` makes, minus the deleting: drop the
    // single-instance socket first so the child becomes primary instead of
    // handing straight back to a process on its way out, then exec a fresh one
    // in its own process group.
    //
    // Nothing is saved here on purpose. The session is written by the 500 ms
    // timer's heartbeat and on every track change, and closing the window saves
    // nothing extra — so this loses exactly as little as quitting by hand does,
    // and duplicating that write is a second copy to keep in step.
    {
        let weak = ui.as_weak();
        ui.on_restart_now(move || {
            // Exit only once a replacement is actually running. Swallowing the
            // spawn error and exiting regardless is what turned a failed
            // restart into "Tunante closed and never came back".
            match relaunch() {
                Ok(()) => std::process::exit(0),
                Err(e) => {
                    let Some(ui) = weak.upgrade() else { return };
                    ui.set_update_status(SharedString::from(e.clone()));
                    ui.set_update_note(SharedString::from(e));
                }
            }
        });
    }
    {
        let (db, pending) = (db.clone(), update_pending.clone());
        let weak = ui.as_weak();
        ui.on_skip_update(move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some((version, _)) = pending.borrow_mut().take() {
                ui.set_update_available(SharedString::new());
                let _ = db.set_setting("update.skip_version", &version);
            }
            ui.set_update_skippable(false);
            ui.set_update_status(SharedString::from(
                tunante_core::i18n::tr("v{} — toca para comprobar").replace("{}", update::CURRENT_VERSION),
            ));
        });
    }

    ui.set_desktop_entry_label(SharedString::from("＋"));
    {
        let weak = ui.as_weak();
        ui.on_make_desktop_entry(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_desktop_entry_label(SharedString::from(
                match integrate::make_desktop_entry() {
                    Ok(()) => tunante_core::i18n::tr("hecho ✓"),
                    Err(e) => e,
                },
            ));
        });
    }

    // --- The equalizer section -----------------------------------------------
    //
    // One pattern five times: mutate the mirrored config, push it into the
    // engine's atomics (audible on the track already playing), persist it.
    {
        let (cfg, db, player, weak) =
            (dsp_config.clone(), db.clone(), player.clone(), ui.as_weak());
        ui.on_toggle_eq(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut c = cfg.borrow_mut();
            c.eq_enabled = !c.eq_enabled;
            ui.set_eq_enabled(c.eq_enabled);
            ui.set_dsp_status(SharedString::from(dsp_status(&c)));
            store_dsp(&db, &player, &c);
        });
    }
    {
        let (cfg, db, player, weak) =
            (dsp_config.clone(), db.clone(), player.clone(), ui.as_weak());
        ui.on_set_eq_band(move |band, v| {
            let Some(ui) = weak.upgrade() else { return };
            let mut c = cfg.borrow_mut();
            let v = v.clamp(-12.0, 12.0);
            match band {
                0 => c.eq_low_db = v,
                1 => c.eq_mid_db = v,
                _ => c.eq_high_db = v,
            }
            // Dragging a band while the section is off would move a slider
            // that changes nothing — turning it on is what the gesture meant.
            c.eq_enabled = true;
            ui.set_eq_enabled(true);
            ui.set_eq_low(c.eq_low_db);
            ui.set_eq_mid(c.eq_mid_db);
            ui.set_eq_high(c.eq_high_db);
            ui.set_dsp_status(SharedString::from(dsp_status(&c)));
            store_dsp(&db, &player, &c);
        });
    }
    {
        let (cfg, db, player, weak) =
            (dsp_config.clone(), db.clone(), player.clone(), ui.as_weak());
        ui.on_set_preamp(move |v| {
            let Some(ui) = weak.upgrade() else { return };
            let mut c = cfg.borrow_mut();
            c.preamp_db = v.clamp(-12.0, 12.0);
            // A slider with no separate switch: zero means off, which is also
            // what the bar shows.
            c.preamp_enabled = c.preamp_db.abs() >= 0.5;
            ui.set_preamp_db(c.preamp_db);
            ui.set_dsp_status(SharedString::from(dsp_status(&c)));
            store_dsp(&db, &player, &c);
        });
    }
    {
        let (cfg, db, player, weak) =
            (dsp_config.clone(), db.clone(), player.clone(), ui.as_weak());
        ui.on_toggle_mono(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut c = cfg.borrow_mut();
            c.mono = !c.mono;
            ui.set_dsp_mono(c.mono);
            ui.set_dsp_status(SharedString::from(dsp_status(&c)));
            store_dsp(&db, &player, &c);
        });
    }
    {
        let (cfg, db, player, weak) =
            (dsp_config.clone(), db.clone(), player.clone(), ui.as_weak());
        ui.on_toggle_mono_compensate(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut c = cfg.borrow_mut();
            c.mono_compensate = !c.mono_compensate;
            ui.set_dsp_mono_compensate(c.mono_compensate);
            ui.set_dsp_status(SharedString::from(dsp_status(&c)));
            store_dsp(&db, &player, &c);
        });
    }
    {
        let (cfg, db, player, weak) =
            (dsp_config.clone(), db.clone(), player.clone(), ui.as_weak());
        ui.on_toggle_mono_phase(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut c = cfg.borrow_mut();
            c.mono_phase_safe = !c.mono_phase_safe;
            ui.set_dsp_mono_phase(c.mono_phase_safe);
            ui.set_dsp_status(SharedString::from(dsp_status(&c)));
            store_dsp(&db, &player, &c);
        });
    }
    {
        let (cfg, db, player, weak) =
            (dsp_config.clone(), db.clone(), player.clone(), ui.as_weak());
        ui.on_toggle_limiter(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut c = cfg.borrow_mut();
            c.limiter = !c.limiter;
            ui.set_dsp_limiter(c.limiter);
            ui.set_dsp_status(SharedString::from(dsp_status(&c)));
            store_dsp(&db, &player, &c);
        });
    }
    {
        let (cfg, db, player, weak) =
            (dsp_config.clone(), db.clone(), player.clone(), ui.as_weak());
        ui.on_set_balance(move |v| {
            let Some(ui) = weak.upgrade() else { return };
            let mut c = cfg.borrow_mut();
            // Snap the middle: nobody can drop a finger on exactly 0.0, and a
            // balance of 0.03 is indistinguishable from a broken speaker.
            c.balance = if v.abs() < 0.05 { 0.0 } else { v.clamp(-1.0, 1.0) };
            ui.set_dsp_balance(c.balance);
            ui.set_dsp_status(SharedString::from(dsp_status(&c)));
            store_dsp(&db, &player, &c);
        });
    }
    {
        let (cfg, db, player, weak) =
            (dsp_config.clone(), db.clone(), player.clone(), ui.as_weak());
        ui.on_set_width(move |v| {
            let Some(ui) = weak.upgrade() else { return };
            let mut c = cfg.borrow_mut();
            // Same snap at 1.0, and the enable flag follows the value — a
            // slider with no separate switch, like the preamp.
            c.width = if (v - 1.0).abs() < 0.05 { 1.0 } else { v.clamp(0.0, 2.0) };
            c.width_enabled = (c.width - 1.0).abs() > 0.01;
            ui.set_dsp_width(c.width);
            ui.set_dsp_status(SharedString::from(dsp_status(&c)));
            store_dsp(&db, &player, &c);
        });
    }
    {
        let (db, weak) = (db.clone(), ui.as_weak());
        ui.on_cycle_rating_priority(move || {
            let Some(ui) = weak.upgrade() else { return };
            let current = db
                .get_setting("rating_source_priority")
                .ok()
                .flatten()
                .unwrap_or_default();
            // Three sensible presets rather than a reorderable list: who
            // wins — the database, the file's tag, or the folder's m3u.
            let next = match current.as_str() {
                "file,folder,db" => "folder,file,db",
                "folder,file,db" => "db,file,folder",
                _ => "file,folder,db",
            };
            let _ = db.set_setting("rating_source_priority", next);
            ui.set_rating_priority_label(SharedString::from(rating_priority_label(
                Some(next),
            )));
        });
    }

    // --- Search --------------------------------------------------------------
    {
        let (db, rows_model, tree, views) =
            (db.clone(), rows_model.clone(), tree.clone(), views.clone());
        let (player_q, lib_ctx_q) = (player.clone(), lib_ctx.clone());
        let (tree_f, db_f, rows_model_f) = (tree.clone(), db.clone(), rows_model.clone());
        let weak = ui.as_weak();
        // The queue follows the list it was played from as the search
        // narrows or widens it, the way the table's does.
        let follow = move |ui: &AppWindow| {
            follow_library(ui, &tree_f, &db_f, &rows_model_f, &player_q, &lib_ctx_q)
        };
        ui.on_search_changed(move |text| {
            let Some(ui) = weak.upgrade() else { return };
            let q = text.trim().to_string();

            // Two different things share one field, on purpose.
            //
            // In the tree it is a search: the whole library, through the FTS5
            // index, because that is the view you use when you do not know
            // where a thing is.
            //
            // In Discos and Consolas it is a filter over what is on screen.
            // Searching the whole library from a grid of albums would replace
            // the grid with a list of tracks, which is the one thing the grid
            // exists not to be — and inside a console it would silently leave
            // that console.
            if tree.borrow().mode != library::Mode::Tree {
                tree.borrow_mut().filter = q;
                refresh_library(&ui, &tree, &db, &views);
                follow(&ui);
                return;
            }

            // Empty query returns to the tree rather than listing everything:
            // the whole point of not materialising the library is not to do that.
            if q.is_empty() {
                refresh_library(&ui, &tree, &db, &views);
                follow(&ui);
                return;
            }

            // Straight to the FTS5 index that already exists in the schema,
            // capped: nobody reads past a few hundred hits, and building more
            // rows than that is memory spent on nothing.
            let hits = db.search_tracks(&q).unwrap_or_default();
            // Folders first, capped at 50 like the old «Find folder…» box;
            // tapping one reveals it in the tree (see library-activated).
            let folder_rows: Vec<library::Row> = tree
                .borrow()
                .matching_folders(&db, &q, 50)
                .into_iter()
                .map(|(path, n)| library::Row {
                    label: std::path::Path::new(&path)
                        .file_name()
                        .map(|f| f.to_string_lossy().to_string())
                        .unwrap_or_else(|| path.clone()),
                    detail: library::pistas(n),
                    depth: 0,
                    is_folder: true,
                    expanded: false,
                    path,
                })
                .collect();
            let rows: Vec<library::Row> = folder_rows
                .into_iter()
                .chain(hits
                .iter()
                .take(300)
                .map(|t| library::Row {
                    label: if t.title.is_empty() { t.path.clone() } else { t.title.clone() },
                    detail: library::format_duration(t.duration_ms),
                    depth: 0,
                    is_folder: false,
                    expanded: false,
                    path: t.path.clone(),
                }))
                .collect();
            ui.set_library_total(hits.len() as i32);
            ui.set_library_grid(false);
            grid_model.set_vec(Vec::new());
            rows_model.set_vec(to_ui_rows(&rows));
            follow(&ui);
        });
    }

    // --- Lock screen and headset buttons -------------------------------------
    //
    // The D-Bus server runs on its own thread; commands come back over a
    // channel that the progress timer below drains. Going through a channel
    // rather than `invoke_from_event_loop` keeps the player's `Rc` on one
    // thread, where it belongs, instead of forcing the whole graph to be `Send`.
    let (mpris_tx, mpris_rx) = mpris::spawn();

    // Watches whether the sound has anywhere to go. Cheap and silent until it
    // has something to say; see output.rs for why this is not a rodio question.
    let output_watch = output::spawn();
    let was_silent = std::cell::Cell::new(false);

    // --- Progress, and moving to the next track when one ends ---------------
    {
        // "Set this to that", for the desktop dialog's drop-down lists. Every
        // setting already has a tap-to-cycle handler that persists and applies
        // the next value; walking that ring until the value reads as asked
        // reuses all of it, with nothing to keep in step. The rings are 2–13
        // long; 20 steps is the ceiling, not an expectation.
        let (weak, sleep) = (ui.as_weak(), sleep.clone());
        ui.on_set_choice(move |setting, key| {
            let Some(ui) = weak.upgrade() else { return };
            let (setting, key) = (setting.to_string(), key.to_string());
            if setting == "sleep" {
                // The sleep row's state lives in the timer and reaches the UI
                // on the next tick, so count the steps from the timer itself:
                // off → 15 → 30 → 60 → off, as on_cycle_sleep walks it.
                let ring = [0, 15, 30, 60];
                let current = {
                    let t = sleep.borrow();
                    if !t.is_running() { 0 } else { match t.remaining_minutes() { 0..=15 => 15, 16..=30 => 30, _ => 60 } }
                };
                let target: i64 = key.parse().unwrap_or(0);
                let (ci, ti) = (ring.iter().position(|v| *v == current).unwrap_or(0), ring.iter().position(|v| *v == target).unwrap_or(0));
                for _ in 0..((ti + ring.len() - ci) % ring.len()) {
                    ui.invoke_cycle_sleep();
                }
                return;
            }
            for _ in 0..20 {
                let done = match setting.as_str() {
                    "loops" => ui.get_loop_count().to_string() == key,
                    "fade" => ui.get_fade_seconds().to_string() == key,
                    "crossfade" => ui.get_crossfade_secs().to_string() == key,
                    "resume" => ui.get_resume_max_hours().to_string() == key,
                    "short" => ui.get_short_filter_secs().to_string() == key,
                    "loopmax" => ui.get_loop_max_mins().to_string() == key,
                    "vgm" => ui.get_vgm_loops_label() == key.as_str(),
                    "trayclick" => ui.get_tray_click_label() == key.as_str(),
                    "traystyle" => ui.get_tray_style_label() == key.as_str(),
                    "coverfit" => ui.get_cover_fit_label() == key.as_str(),
                    "rating" => ui.get_rating_priority_label() == key.as_str(),
                    "albumgame" => ui.get_album_game_label() == key.as_str(),
                    "language" => {
                        let cur = ui.get_language_label();
                        let shown = if cur.is_empty() { tunante_core::i18n::tr("Sistema") } else { cur.to_string() };
                        shown == key
                    }
                    s if s.starts_with("mouse:") => {
                        let label = match &s[6..] {
                            "back" => ui.get_mouse_back_label(),
                            "forward" => ui.get_mouse_forward_label(),
                            "side" => ui.get_mouse_side_label(),
                            _ => ui.get_mouse_extra_label(),
                        };
                        label == key.as_str()
                    }
                    _ => true,
                };
                if done {
                    break;
                }
                match setting.as_str() {
                    "loops" => ui.invoke_cycle_loops(),
                    "fade" => ui.invoke_cycle_fade(),
                    "crossfade" => ui.invoke_cycle_crossfade(),
                    "resume" => ui.invoke_cycle_resume_hours(),
                    "short" => ui.invoke_cycle_short_filter(),
                    "loopmax" => ui.invoke_cycle_loop_max(),
                    "vgm" => ui.invoke_cycle_vgm_loops(),
                    "trayclick" => ui.invoke_cycle_tray_click(),
                    "traystyle" => ui.invoke_cycle_tray_style(),
                    "coverfit" => ui.invoke_cycle_cover_fit(),
                    "rating" => ui.invoke_cycle_rating_priority(),
                    "albumgame" => ui.invoke_toggle_album_game(),
                    "language" => ui.invoke_cycle_language(),
                    s if s.starts_with("mouse:") => ui.invoke_cycle_mouse_action(SharedString::from(&s[6..])),
                    _ => {}
                }
            }
        });
    }

    let timer = slint::Timer::default();
    {
        let player = player.clone();
        let queue_model = queue_model.clone();
        let (db, tree, rows_model) = (db.clone(), tree.clone(), rows_model.clone());
        let (views, library_dirty, sync_watches) =
            (views.clone(), library_dirty.clone(), sync_watches.clone());
        let dropped_tracks_t = dropped_tracks.clone();
        let (table_state, table_model) = (table_state.clone(), table_model.clone());
        let (cover_model, cover_urls) = (cover_model.clone(), cover_urls.clone());
        let bulk_plans_model = bulk_plans_model.clone();
        let (names_pending, names_rows_model) =
            (names_pending.clone(), names_rows_model.clone());
        let (reclass_gen, sugg_model) = (reclass_gen.clone(), sugg_model.clone());
        let log_model = log_model.clone();
        let (log_level, log_filter) = (log_level.clone(), log_filter.clone());
        let update_manual = update_manual.clone();
        let pinned_model = pinned_model.clone();
        let folders_model = folders_model.clone();
        let consoles_side = consoles_side.clone();
        let badge_fp = badge_fp.clone();
        let tray_click = tray_click.clone();
        let cover_gen = cover_gen.clone();
        // What is already in the database, so a tick that changes nothing writes
    // nothing.
    let saved_icon_pos: std::rc::Rc<std::cell::Cell<Option<(i32, i32)>>> =
        std::rc::Rc::new(std::cell::Cell::new(tray::icon_pos()));
    let vol_tooltip_hold = Rc::new(std::cell::Cell::new(0u8));
    {
        // Five percent a notch, the panel beside the icon, and the tooltip
        // saying the same for the same second and a half. Registered rather
        // than inlined in the timer so the tray thread can run it the moment
        // the wheel turns.
        let player = player.clone();
        let weak = ui.as_weak();
        let hold = vol_tooltip_hold.clone();
        TRAY_SCROLL.with(|w| {
            *w.borrow_mut() = Some(Box::new(move || {
                let notches = tray::take_scroll();
                if notches == 0 {
                    return;
                }
                let Some(ui) = weak.upgrade() else { return };
                // The 500 ms tick may be holding the player; those notches
                // stay in the tray's counter and the next call takes them.
                let Ok(mut borrowed) = player.try_borrow_mut() else { return };
                let Some(p) = borrowed.as_mut() else { return };
                let v = (p.volume() + notches as f32 * 0.05).clamp(0.0, 1.0);
                p.set_volume(v);
                ui.set_volume(p.volume());
                osd::show_volume(
                    (v * 100.0).round() as u32,
                    ui.global::<Theme>().get_dark(),
                    tray::icon_pos(),
                );
                tray::set_tooltip(
                    &tunante_core::i18n::tr("Volumen {}%")
                        .replace("{}", &format!("{:.0}", v * 100.0)),
                );
                hold.set(3);
            }));
        });
    }
    {
        // Anything the tray asked for. Same shapes as MPRIS, plus the two only
        // a tray can mean: the window and the app. Registered, like the wheel,
        // so a click is answered the moment it happens — waiting for the next
        // 500 ms tick made the icon feel like it had not heard.
        let player = player.clone();
        let db = db.clone();
        let queue_model = queue_model.clone();
        let tray_click = tray_click.clone();
        let weak = ui.as_weak();
        TRAY_ACTIONS.with(|w| {
            *w.borrow_mut() = Some(Box::new(move || {
                let Some(ui) = weak.upgrade() else { return };
                // The tick may be holding the player; the actions stay queued
                // and its own call to this takes them.
                let Ok(mut borrowed) = player.try_borrow_mut() else { return };
                let Some(p) = borrowed.as_mut() else { return };
                while let Some(action) = tray::poll() {
                    match action {
                        tray::TrayAction::PlayPause => p.toggle_play(),
                        tray::TrayAction::Next => {
                            let _ = p.next();
                            adopt_pending_context(p, &db);
                        }
                        tray::TrayAction::Prev => {
                            let _ = p.prev();
                        }
                        tray::TrayAction::ToggleWindow => {
                            // Left-click and the menu's Mostrar/Ocultar: always
                            // show or hide the window. A tray icon exists to
                            // bring the window back — that is not a preference.
                            toggle_window(&ui);
                            continue;
                        }
                        tray::TrayAction::MiddleClick => {
                            // Middle-click runs the configurable action; its
                            // default ("toggle") is the same show/hide.
                            match tray_click.borrow().as_str() {
                                "play_pause" => p.toggle_play(),
                                "stop" => p.stop(),
                                "next_track" => {
                                    let _ = p.next();
                                    adopt_pending_context(p, &db);
                                }
                                "next_track_with_fade" => {
                                    // Force the fade even when the setting is
                                    // off: flip it for this one change — the
                                    // machine reads it at play time.
                                    let was = ui.get_crossfade_secs();
                                    if was == 0 {
                                        let engine = p.engine_mut();
                                        engine.set_fade_on_track_change(true);
                                        engine.set_fade_seconds(4.0);
                                    }
                                    let _ = p.next();
                                    adopt_pending_context(p, &db);
                                    if was == 0 {
                                        p.engine_mut().set_fade_on_track_change(false);
                                    }
                                }
                                _ => {
                                    toggle_window(&ui);
                                    continue;
                                }
                            }
                        }
                        tray::TrayAction::Quit => {
                            let _ = slint::quit_event_loop();
                        }
                    }
                    // Only for what touched playback: the window's show/hide
                    // `continue`s past it, because redoing the cover and the
                    // queue marker costs the first frame a noticeable wait.
                    push_now_playing(&ui, p);
                    sync_queue_marker(p, &queue_model);
                }
            }));
        });
    }
        let pending_search = pending_search.clone();
        let (table_scroll, table_scroll_dirty, table_scroll_restored) = (
            table_scroll.clone(),
            table_scroll_dirty.clone(),
            table_scroll_restored.clone(),
        );
        let art_try: Rc<RefCell<String>> = Rc::new(RefCell::new(String::new()));
        // The last track path written to the session, so a change can be saved
        // the instant it happens rather than waiting for the 5 s heartbeat.
        let last_saved_path: RefCell<Option<String>> = RefCell::new(None);
        // Which version of the queue's list the session holds.
        let saved_context = std::cell::Cell::new(u64::MAX);
        let theme_mode = theme_mode.clone();
        let update_pending = update_pending.clone();
        let sleep = sleep.clone();
        let played_scope_t = played_scope.clone();
        let scan_quiet_t = scan_quiet.clone();
        let start_scan_t = start_scan.clone();
        let netui_t = netui.clone();
        let net_ctx_t = net_ctx.clone();
        /// How long after the window opens the startup scan begins, in 500 ms
        /// ticks. The first seconds belong to the window — models, covers, the
        /// session being resumed — and a walk of a large folder competing with
        /// that is felt on screen.
        const STARTUP_SCAN_TICKS: u64 = 10;
        let mut startup_scan_done = false;
        let mut ticks: u64 = 0;
        let weak = ui.as_weak();
        timer.start(
            slint::TimerMode::Repeated,
            std::time::Duration::from_millis(500),
            move || {
                let Some(ui) = weak.upgrade() else { return };

                // Anything the wheel or a click left behind: the tray wakes
                // the loop for each, so these normally find nothing. They run
                // before the player is borrowed below, because they borrow it
                // too.
                run_tray_scroll();
                run_tray_actions();

                // The folder dialog answered. During the onboarding the folders
                // join its list; from Ajustes they join the library directly.
                while let Ok(paths) = dialog_rx.try_recv() {
                    if ui.get_setup_mode() {
                        for p in paths {
                            let s = SharedString::from(p.to_string_lossy().to_string());
                            let dup = (0..onboard_folders.row_count())
                                .any(|i| onboard_folders.row_data(i).as_deref() == Some(s.as_str()));
                            if !dup {
                                onboard_folders.push(s);
                            }
                        }
                    } else {
                        adopt_folders(&ui, paths, true);
                    }
                }

                // Network sources: reconnects, automatic refreshes, and what
                // their workers finished.
                let net_tick = netui_t.tick(&db);
                {
                    let scope = match &table_state.borrow().scope {
                        Scope::Folder(p) | Scope::Tree(p) => Some(p.clone()),
                        _ => None,
                    };
                    netview::tick(&ui, &net_ctx_t, &net_tick, scope.as_deref());
                }
                if net_tick.library_changed {
                    library_dirty.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                if net_tick.art_changed {
                    art_dirty.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                if net_tick.sources_changed && !net_tick.library_changed {
                    refresh_pinned(&db, &pinned_model);
                }
                for (id, ok, message) in &net_tick.indexed {
                    log::info!("red: {id} {}: {message}", if *ok { "actualizada" } else { "falló" });
                }

                // Scan progress, and the handover when it finishes.
                let mut scan_done = false;
                while let Ok(msg) = scan_rx.try_recv() {
                    match msg {
                        Some((scanned, total, added)) => {
                            // The modal's bar and counters; the text stays as
                            // the one line the desktop's strip used to show.
                            ui.set_scan_done(scanned as i32);
                            ui.set_scan_total(total as i32);
                            ui.set_scan_found(added as i32);
                            // The status string is what puts the modal on
                            // screen, so the quiet scan never sets it.
                            if scan_quiet_t.get() {
                                continue;
                            }
                            ui.set_scan_status(SharedString::from(
                                tunante_core::i18n::tr("Analizando {}/{}\n{} pistas encontradas")
                                    .replacen("{}", &scanned.to_string(), 1)
                                    .replacen("{}", &total.to_string(), 1)
                                    .replacen("{}", &added.to_string(), 1),
                            ));
                        }
                        None => scan_done = true,
                    }
                }
                // Covers arrived: drop what we remember about folder art —
                // including the misses — and redraw whatever is on screen.
                if art_dirty.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    art_cache.borrow_mut().clear();
                    // `art_seen` is the other half of that memory: it is what
                    // stops a rebuild from asking twice. Forgetting the cache
                    // without forgetting it left every folder marked as already
                    // requested and nothing left to answer with, so the whole
                    // grid went blank until the app was restarted — and this
                    // fires on ordinary playback, every time auto-covers looks
                    // for the playing track's art. The two are cleared together.
                    views.art_seen.borrow_mut().clear();
                    let path = ui.get_now_path().to_string();
                    refresh_artwork(&ui, (!path.is_empty()).then_some(path.as_str()), MAX_ART_SIDE);
                    // The whole view, not just the rows: a grid only re-asks for
                    // its covers while its cards are being built.
                    refresh_library(&ui, &tree, &db, &views);
                }

                // Following the system: the watcher thread refreshed its
                // atomic; apply only on an actual flip so the binding does
                // not churn every half second.
                if theme_mode.get() == 2 {
                    if let Some(dark) = theme_watch::prefers_dark() {
                        if ui.global::<Theme>().get_dark() != dark {
                            ui.global::<Theme>().set_dark(dark);
                        }
                    }
                }

                // The error toast ages out at ~8 s, the old desktop's clock.
                if !ui.get_error_toast().is_empty() {
                    let age = ui.get_error_toast_age() + 1;
                    if age >= 16 {
                        ui.set_error_toast(SharedString::new());
                        ui.set_error_toast_age(0);
                    } else {
                        ui.set_error_toast_age(age);
                    }
                }

                if ui.get_showing_log() {
                    refresh_log(&log_model, log_level.get(), &log_filter.borrow());
                }

                while let Ok(label) = loose_rx.try_recv() {
                    ui.set_add_files_label(SharedString::from(label));
                }

                // Grid covers decoded off-thread: fill each waiting card in
                // place, so switching to Discos paints at once and the art
                // arrives a moment later instead of blocking the whole view.
                while let Ok((dir, w, h, bytes)) = art_done_rx.try_recv() {
                    let img = if bytes.is_empty() {
                        slint::Image::default()
                    } else {
                        let mut buf =
                            slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(w, h);
                        buf.make_mut_bytes().copy_from_slice(&bytes);
                        slint::Image::from_rgba8(buf)
                    };
                    {
                        let mut c = views.art.borrow_mut();
                        if c.len() >= ART_CACHE {
                            c.remove(0);
                        }
                        c.push((dir.clone(), img.clone()));
                    }
                    let lines = views.art_lines.borrow();
                    if let Some(positions) = views.art_pos.borrow().get(&dir) {
                        for &(li, ci) in positions {
                            if let Some(line_m) = lines.get(li) {
                                if let Some(mut cell) = line_m.row_data(ci) {
                                    cell.art = img.clone();
                                    line_m.set_row_data(ci, cell);
                                }
                            }
                        }
                    }
                }

                // The updater's worker reported in.
                while let Ok(msg) = update_rx.try_recv() {
                    match msg {
                        update::UpdateMsg::UpToDate => {
                            ui.set_update_available(SharedString::new());
                            ui.set_update_status(SharedString::from(
                                tunante_core::i18n::tr("al día (v{})").replace("{}", update::CURRENT_VERSION),
                            ));
                        }
                        update::UpdateMsg::Available { version, url } => {
                            if !update_manual.get()
                                && update_skipped.as_deref() == Some(version.as_str())
                            {
                                // The startup check found the one version the
                                // user asked not to hear about again.
                                continue;
                            }
                            update_manual.set(false);
                            // "Auto-update on startup" means: when one is
                            // found, install it — whether the check was the
                            // silent one at startup or a tap on the button.
                            if ui.get_auto_update() {
                                ui.set_update_available(SharedString::new());
                                ui.set_update_status(SharedString::from(
                                    tunante_core::i18n::tr("descargando v{}…").replace("{}", &version),
                                ));
                                update::spawn_install(update_tx.clone(), version, url);
                            } else {
                                // Offered: the button itself becomes "Instalar vX".
                                ui.set_update_available(SharedString::from(version.as_str()));
                                ui.set_update_status(SharedString::from(
                                    tunante_core::i18n::tr("v{} disponible").replace("{}", &version),
                                ));
                                ui.set_update_skippable(true);
                                // And, the part Ajustes could never do on its
                                // own: say so where somebody is actually
                                // looking. This is what "Avisar de
                                // actualizaciones al arrancar" promises.
                                ui.set_update_note(SharedString::new());
                                ui.set_update_working(false);
                                ui.set_update_offer(SharedString::from(version.as_str()));
                                *update_pending.borrow_mut() = Some((version, url));
                            }
                        }
                        update::UpdateMsg::Installed(version) => {
                            ui.set_update_available(SharedString::new());
                            ui.set_update_working(false);
                            ui.set_update_note(SharedString::new());
                            // With the modal open this turns it into the
                            // restart prompt; with it closed — the silent
                            // auto-update — the corner nudge takes it, which is
                            // the only word anybody gets on that path.
                            ui.set_update_ready(SharedString::from(version.as_str()));
                            ui.set_update_status(SharedString::from(
                                tunante_core::i18n::tr("v{} instalada — reinicia la app").replace("{}", &version),
                            ));
                        }
                        update::UpdateMsg::Error(e) => {
                            // An install somebody asked for has to say why it
                            // stopped even when the silent startup check would
                            // not: the modal hides its verbs while it works, so
                            // a swallowed error would strand it with nothing but
                            // "Más tarde".
                            ui.set_update_working(false);
                            if !ui.get_update_offer().is_empty() {
                                ui.set_update_note(SharedString::from(e.clone()));
                            }
                            // The silent startup check failing (no network,
                            // package-managed build) is not worth a row of
                            // red text nobody asked for.
                            if update_manual.get() {
                                ui.set_update_status(SharedString::from(e));
                            }
                            update_manual.set(false);
                        }
                    }
                }

                // The cover picker's worker reported in.
                while let Ok(msg) = cover_rx.try_recv() {
                    match msg {
                        CoverMsg::Status(text) => {
                            ui.set_cover_status(SharedString::from(text));
                        }
                        CoverMsg::Options { generation, hits: list } => {
                            // Drop a stale search's results (they'd paint one
                            // game's covers under another game's title).
                            if generation != cover_gen.get() {
                                continue;
                            }
                            if list.is_empty() {
                                ui.set_cover_status(SharedString::from(tunante_core::i18n::tr(
                                    "Sin resultados. Prueba con otro nombre.",
                                )));
                                cover_model.set_vec(Vec::new());
                                cover_urls.borrow_mut().clear();
                                continue;
                            }
                            ui.set_cover_status(SharedString::new());
                            let mut u = cover_urls.borrow_mut();
                            u.clear();
                            let rows: Vec<CoverCandidate> = list
                                .into_iter()
                                .map(|hit| {
                                    u.push(hit.url);
                                    let img = hit
                                        .bytes
                                        .and_then(|b| image::load_from_memory(&b).ok())
                                        .map(|d| d.thumbnail(192, 192).to_rgba8())
                                        .map(|rgba| {
                                            let mut buf = slint::SharedPixelBuffer::<
                                                slint::Rgba8Pixel,
                                            >::new(
                                                rgba.width(), rgba.height()
                                            );
                                            buf.make_mut_bytes().copy_from_slice(rgba.as_raw());
                                            slint::Image::from_rgba8(buf)
                                        })
                                        .unwrap_or_default();
                                    CoverCandidate {
                                        img,
                                        source: SharedString::from(hit.source),
                                        name: SharedString::from(hit.name),
                                        conf: SharedString::from(hit.conf),
                                    }
                                })
                                .collect();
                            cover_model.set_vec(rows);
                            ui.set_cover_status(SharedString::new());
                        }
                        CoverMsg::Saved => {
                            ui.set_cover_status(SharedString::new());
                            ui.set_covering(false);
                            // The folder-art cache remembers misses too; this
                            // is the flag that makes the new cover show up.
                            art_dirty.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                        CoverMsg::BulkProgress(done, total) => {
                            ui.set_bulk_done(done as i32);
                            ui.set_bulk_total(total as i32);
                        }
                        CoverMsg::BulkStatus(text) => {
                            ui.set_bulk_status(SharedString::from(text));
                        }
                        CoverMsg::BulkPlans(rows) => {
                            let would = rows.iter().filter(|r| r.4).count();
                            ui.set_bulk_status(SharedString::from(
                                tunante_core::i18n::tr("{} juegos · {} se escribirían")
                                    .replacen("{}", &rows.len().to_string(), 1)
                                    .replacen("{}", &would.to_string(), 1
                            )));
                            bulk_plans_model.set_vec(
                                rows.into_iter()
                                    .map(|(game, console, source, action, will_write)| PlanRow {
                                        game: SharedString::from(game),
                                        console: SharedString::from(console),
                                        source: SharedString::from(source),
                                        action: SharedString::from(action),
                                        will_write,
                                    })
                                    .collect::<Vec<_>>(),
                            );
                            ui.set_bulk_busy(false);
                        }
                        CoverMsg::NamesReady { titles, lengths, named } => {
                            let rows: Vec<SharedString> = titles
                                .iter()
                                .enumerate()
                                .map(|(i, t)| {
                                    let title = if t.is_empty() { "—" } else { t.as_str() };
                                    let len = lengths.get(i).map(String::as_str).unwrap_or("");
                                    SharedString::from(if len.is_empty() {
                                        format!("{:>2} · {}", i + 1, title)
                                    } else {
                                        format!("{:>2} · {} · {}", i + 1, title, len)
                                    })
                                })
                                .collect();
                            ui.set_names_status(SharedString::from(
                                tunante_core::i18n::tr(
                                    "{} de {} con nombre. Se escribe un .m3u junto al fichero.",
                                )
                                .replacen("{}", &named.to_string(), 1)
                                .replacen("{}", &titles.len().to_string(), 1),
                            ));
                            names_rows_model.set_vec(rows);
                            *names_pending.borrow_mut() =
                                Some((String::new(), titles, lengths));
                            ui.set_names_can_apply(true);
                        }
                        CoverMsg::NamesProblem(text) => {
                            ui.set_names_status(SharedString::from(text));
                            ui.set_names_can_apply(false);
                        }
                        CoverMsg::NamesApplied(n) => {
                            ui.set_names_status(SharedString::from(
                                tunante_core::i18n::tr("{} pistas renombradas.").replace("{}", &n.to_string()),
                            ));
                            // The rows changed under every cache; the watcher's
                            // flag re-reads them all.
                            library_dirty.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                        CoverMsg::ReclassSuggestions { generation, names } => {
                            if generation
                                == reclass_gen.load(std::sync::atomic::Ordering::SeqCst)
                            {
                                sugg_model.set_vec(
                                    names
                                        .into_iter()
                                        .map(SharedString::from)
                                        .collect::<Vec<_>>(),
                                );
                            }
                        }
                        CoverMsg::BulkDone { written, stamp } => {
                            ui.set_bulk_done(0);
                            ui.set_bulk_total(0);
                            ui.set_bulk_status(SharedString::from(
                                tunante_core::i18n::tr("{} carátulas escritas")
                                    .replace("{}", &written.to_string()),
                            ));
                            ui.set_bulk_busy(false);
                            let _ = db.set_setting("mini.last_cover_run", &stamp.to_string());
                            ui.set_undo_covers_label(SharedString::from(tunante_core::i18n::tr("disponible")));
                            art_dirty.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                }

                if scan_done {
                    let was_quiet = scan_quiet_t.replace(false);
                    ui.set_scan_status(SharedString::new());
                    ui.set_scan_done(0);
                    ui.set_scan_total(0);
                    ui.set_scan_found(0);
                    // The roots only exist once the scan has been asked for, so
                    // the tree is rebuilt here rather than at startup.
                    let roots: Vec<PathBuf> = db
                        .get_monitored_folders()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|f| PathBuf::from(f.path))
                        .collect();
                    *tree.borrow_mut() = library::Tree::new(roots);
                    let rows = tree.borrow().rows(&db);
                    ui.set_library_total(rows.len() as i32);
                    rows_model.set_vec(to_ui_rows(&rows));
                    // Landing on the library is the answer to "I pressed
                    // rescan". Nobody pressed anything for the quiet one, and
                    // yanking the view out from under whatever they were doing
                    // would be the bug, not the feature.
                    if !was_quiet {
                        ui.set_tab(2);
                    }
                    // The folder list can have just grown; watch the newcomers.
                    sync_watches();
                    // And everything on screen re-reads the database: the
                    // desktop's table, sidebar and counts were left showing
                    // the library as it was before the scan, until a restart.
                    library_dirty.store(true, std::sync::atomic::Ordering::Relaxed);
                }

                // The watcher changed rows underneath: re-read whatever view
                // is on screen, and the table's caches with it.
                if library_dirty.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    // The rows changed on disk: drop the grouped-view caches so
                    // the reads below rebuild from the database.
                    tree.borrow().invalidate();
                    refresh_counts(&db, &ui);
                    refresh_pinned(&db, &pinned_model);
                    refresh_library_folders(&db, &folders_model);
                    refresh_loose(&db, &loose_model);
                    refresh_sidebar_consoles(&db, &tree, &consoles_side);
                    refresh_library(&ui, &tree, &db, &views);
                    let mut st = table_state.borrow_mut();
                    if st.built {
                        st.all = db.get_all_tracks().unwrap_or_default();
                        rebuild_table(&mut st, &table_model);
                    }
                }
                let dropped = std::mem::take(&mut *dropped_tracks_t.lock().unwrap());
                if !dropped.is_empty() {
                    reveal_dropped(&ui, &db, &table_state, &table_model, &dropped);
                }


                // A second launch knocked: bring the window up, and if it
                // carried a file, play it. Before the player borrow below —
                // play_from_path takes the Rc and borrows it itself.
                if let Some(msg) = instance.poll() {
                    let _ = ui.window().show();
                    if let Some(path) = msg.trim().strip_prefix("play ") {
                        play_from_path(&ui, &db, &player, &queue_model, path);
                    }
                }

                let mut guard = player.borrow_mut();
                let Some(p) = guard.as_mut() else { return };

                // Remote tracks: the transport's note, and the ones skipped
                // because they could not be fetched.
                netview::now_note(&ui, &ui.get_now_path(), p.loading(), p.loading_progress());
                if let Some(t) = p.take_toast() {
                    ui.set_error_toast(SharedString::from(t));
                    ui.set_error_toast_age(0);
                }

                // Anything the lock screen or a headset button asked for.
                while let Ok(cmd) = mpris_rx.try_recv() {
                    match cmd {
                        mpris::Command::PlayPause => p.toggle_play(),
                        mpris::Command::Play => {
                            if !p.is_playing() {
                                p.toggle_play()
                            }
                        }
                        mpris::Command::Pause => {
                            if p.is_playing() {
                                p.toggle_play()
                            }
                        }
                        mpris::Command::Stop => p.stop(),
                        mpris::Command::Next => {
                            let _ = p.next();
                            adopt_pending_context(p, &db);
                        }
                        mpris::Command::Previous => {
                            let _ = p.prev();
                        }
                        mpris::Command::SetVolume(v) => p.set_volume(v as f32),
                        mpris::Command::SetRepeat(mode) => p.set_repeat(mode),
                        mpris::Command::SetShuffle(on) => p.set_shuffle(on),
                        // Seeking needs the decoder protocol to grow a seek
                        // command first. Advertised as unsupported, so nothing
                        // well-behaved should be asking.
                        // MPRIS Seek is a relative offset; the player's
                        // seek is absolute, so add from where we are.
                        mpris::Command::Seek(offset_ms) => {
                            let now = p.position_ms() as i64;
                            p.seek((now + offset_ms).max(0) as u64);
                        }
                    }
                    push_now_playing(&ui, p);
                    sync_queue_marker(p, &queue_model);
                }

                if let Some(q) = pending_search.borrow_mut().take() {
                    let _ = db.set_setting("search_query", &q);
                }

                // Restore the table's scroll once its rows exist (the ListView
                // clamps to content, so this must wait for the first build),
                // then persist later scrolling, debounced to this 500 ms tick.
                if !table_scroll_restored.get() && table_state.borrow().built {
                    table_scroll_restored.set(true);
                    let y = table_scroll.get();
                    if y > 0.0 {
                        ui.set_table_restore_y(y);
                        ui.set_table_restore_tick(ui.get_table_restore_tick() + 1);
                    }
                    // The restore's own scrolled() callback re-marks dirty with
                    // the same value; drop it so the first tick writes nothing.
                    table_scroll_dirty.set(false);
                } else if table_scroll_dirty.replace(false) {
                    let _ = db.set_setting("table_scroll_y", &table_scroll.get().to_string());
                }

                // A fresh track with no art, and permission to go get it:
                // one request through the same resolver the bulk run uses,
                // art_dirty repaints when it lands. Tried once per track
                // per session — a miss is not a reason to hammer.
                if ui.get_auto_covers() {
                    let path = ui.get_now_path().to_string();
                    if !path.is_empty()
                        && *art_try.borrow() != path
                        && ui.get_now_art().size().width == 0
                    {
                        *art_try.borrow_mut() = path.clone();
                        if let Some(track) =
                            p.current().filter(|t| t.path == path).cloned()
                        {
                            let store = ui.get_covers_in_folder();
                            let dirty = std::sync::Arc::clone(&art_dirty);
                            std::thread::spawn(move || {
                                let opts = tunante_art::resolver::BulkOptions {
                                    min_confidence: tunante_art::Confidence::High,
                                    ..Default::default()
                                };
                                let req = cover_request_for(&track, store);
                                let _ = cover_resolver().resolve_many(
                                    vec![req],
                                    &opts,
                                    |_| {},
                                );
                                dirty.store(true, std::sync::atomic::Ordering::Relaxed);
                            });
                        }
                    }
                }

                // The queue badges in the table: »N on rows waiting in the
                // user queue. Recomputed only when the queue or the table
                // actually changed — the fingerprint is cheap, 29k
                // set_row_data calls are not.
                {
                    let fp = {
                        let st = table_state.borrow();
                        let paths: Vec<&str> =
                            p.user_queue().iter().map(|t| t.path.as_str()).collect();
                        format!("{}|{}", st.stamp, paths.join("\u{1f}"))
                    };
                    if *badge_fp.borrow() != fp {
                        *badge_fp.borrow_mut() = fp;
                        // If the table is showing the queue, the queue just
                        // changed — re-snapshot and rebuild it in place.
                        {
                            let mut st = table_state.borrow_mut();
                            if matches!(st.scope, Scope::Queue { .. }) {
                                let paths: Vec<String> =
                                    p.user_queue().iter().map(|t| t.path.clone()).collect();
                                st.scope = Scope::Queue { paths };
                                rebuild_table(&mut st, &table_model);
                                drop(st);
                                if let Some(ui2) = ui.as_weak().upgrade() {
                                    ui2.set_table_scope_label(SharedString::from(
                                        scope_label(&db, &table_state.borrow().scope),
                                    ));
                                }
                            }
                        }
                        let pos: std::collections::HashMap<String, usize> = p
                            .user_queue()
                            .iter()
                            .enumerate()
                            .map(|(i, t)| (t.path.clone(), i + 1))
                            .collect();
                        for i in 0..table_model.row_count() {
                            if let Some(mut r) = table_model.row_data(i) {
                                let want = pos
                                    .get(r.path.as_str())
                                    .map(|n| format!("»{n}"))
                                    .unwrap_or_default();
                                if r.queue_pos.as_str() != want {
                                    r.queue_pos = SharedString::from(want);
                                    table_model.set_row_data(i, r);
                                }
                            }
                        }
                    }
                }

                // A global shortcut, wherever the focus was.
                let pending: Vec<shortcuts::Msg> = shortcut_rx
                    .borrow()
                    .as_ref()
                    .map(|rx| rx.try_iter().collect())
                    .unwrap_or_default();
                for msg in pending {
                    match msg {
                        shortcuts::Msg::Status(text) => {
                            ui.set_global_shortcuts_label(SharedString::from(text));
                            continue;
                        }
                        shortcuts::Msg::PlayPause => p.toggle_play(),
                        shortcuts::Msg::Next => {
                            let _ = p.next();
                            adopt_pending_context(p, &db);
                        }
                        shortcuts::Msg::Prev => {
                            let _ = p.prev();
                        }
                    }
                    push_now_playing(&ui, p);
                    sync_queue_marker(p, &queue_model);
                }

                // A thumb button on the mouse, wherever the focus was.
                while let Ok(cmd) = button_rx.try_recv() {
                    let (btn, default) = match cmd {
                        buttons::ButtonCmd::Back => ("back", "prev_track"),
                        buttons::ButtonCmd::Forward => ("forward", "next_track"),
                        buttons::ButtonCmd::Side => ("side", "prev_track"),
                        buttons::ButtonCmd::Extra => ("extra", "next_track"),
                    };
                    let action = db
                        .get_setting(&format!("mouse.{btn}"))
                        .ok()
                        .flatten()
                        .unwrap_or_else(|| default.to_string());
                    // Acts on the already-borrowed player, so it can't go
                    // through the ui.invoke_* path (that re-borrows player).
                    match action.as_str() {
                        "play_pause" => p.toggle_play(),
                        "stop" => p.stop(),
                        "prev_track" => {
                            let _ = p.prev();
                        }
                        "next_track" => {
                            let _ = p.next();
                            adopt_pending_context(p, &db);
                        }
                        "volume_up" => {
                            p.set_volume((p.volume() + 0.05).clamp(0.0, 1.0));
                            ui.set_volume(p.volume());
                        }
                        "volume_down" => {
                            p.set_volume((p.volume() - 0.05).clamp(0.0, 1.0));
                            ui.set_volume(p.volume());
                        }
                        "mute" => {
                            let v = if p.volume() > 0.001 { 0.0 } else { 0.8 };
                            p.set_volume(v);
                            ui.set_volume(v);
                        }
                        "toggle_shuffle" => p.set_shuffle(!p.shuffle()),
                        "cycle_repeat" => {
                            let next = match p.repeat() {
                                tunante_core::RepeatMode::Off => tunante_core::RepeatMode::All,
                                tunante_core::RepeatMode::All => tunante_core::RepeatMode::One,
                                tunante_core::RepeatMode::One => tunante_core::RepeatMode::Off,
                            };
                            p.set_repeat(next);
                        }
                        "focus_search" => {
                            ui.set_focus_filter_tick(ui.get_focus_filter_tick() + 1)
                        }
                        _ => {}
                    }
                    push_now_playing(&ui, p);
                    sync_queue_marker(p, &queue_model);
                }

                // A click on the icon told the tray where it is; keep it, so
                // the next session starts out knowing.
                if let Some((x, y)) = tray::icon_pos() {
                    if saved_icon_pos.get() != Some((x, y)) {
                        saved_icon_pos.set(Some((x, y)));
                        let _ = db.set_setting("tray_icon_x", &x.to_string());
                        let _ = db.set_setting("tray_icon_y", &y.to_string());
                    }
                }

                if p.poll_track_end() {
                    push_now_playing(&ui, p);
                    sync_queue_marker(p, &queue_model);
                }
                // One place adopts a pending context, whatever advanced the
                // queue: the network gate's skips start tracks from deep in
                // the start chain, where no caller would see the request.
                if p.take_pending_context().is_some() {
                    adopt_pending_context(p, &db);
                    sync_queue_marker(p, &queue_model);
                }

                // The output can vanish without anything failing: PulseAudio
                // parks the stream on a null sink and the app plays into it
                // for as long as you let it. See output.rs.
                //
                // Pausing on the way in, once, rather than on every tick: it
                // saves your place and stops the phone decoding into nothing,
                // but if you press play anyway that is your business and the
                // banner is enough of an answer.
                output_watch.note_playing(p.is_playing());
                // Two ways to have no sound, one banner: PulseAudio parking the
                // stream on a null sink, and the engine giving up on a stream
                // that answered every poll with an error.
                let silent = output_watch.is_silent() || p.output_lost();
                if silent != was_silent.get() {
                    was_silent.set(silent);
                    if silent && p.is_playing() {
                        p.toggle_play();
                    }
                    if silent {
                        eprintln!(
                            "aviso: no hay salida de audio; la interfaz funciona, el sonido no"
                        );
                    }
                    ui.set_output_warning(SharedString::from(if silent {
                        tunante_core::i18n::tr("Sin salida de audio")
                    } else {
                        String::new()
                    }));
                }

                ui.set_position_ms(p.position_ms() as i32);
                ui.set_duration_ms(p.duration_ms() as i32);
                ui.set_playing(p.is_playing());

                // Sleep timer. Only counts down while sound is actually coming
                // out: a timer that expires during a pause would be a promise
                // broken in the wrong direction.
                if p.is_playing() {
                    let mut t = sleep.borrow_mut();
                    if t.tick(500) {
                        p.stop();
                    }
                    ui.set_sleep_running(t.is_running());
                    ui.set_sleep_minutes(t.remaining_minutes() as i32);
                }

                // Save the session as we go, not only on exit: a phone app is
                // killed by the system far more often than it is closed, and a
                // resume that only survives a clean exit rarely fires.
                ticks += 1;

                // The library check at startup: once, a few seconds in, and
                // only if Ajustes asks for it.
                //
                // Incremental like any other scan, so on a library nothing has
                // happened to it this is a walk of stat() calls and no probing
                // at all — and quiet, so it never takes the screen.
                if !startup_scan_done && ticks >= STARTUP_SCAN_TICKS {
                    startup_scan_done = true;
                    if get_bool_setting(&db, "scan_on_startup", false) {
                        start_scan_t(&ui, true);
                    }
                }
                if ticks % 10 == 0 {
                    // Same cadence as the desktop's output supervisor: rebuild
                    // the stream if the device died under us or the system
                    // default moved (Bluetooth arriving is the everyday case).
                    // The engine rate-limits itself, so a quiet tick is one
                    // atomic swap and a device-name lookup.
                    if let Some(name) = p.reconcile_output() {
                        eprintln!("salida de audio recuperada: {name}");
                    }
                }
                // The session heartbeat every 5 s, but also the very moment the
                // track changes: a song played and closed inside the 5 s window
                // would otherwise reopen as the previous one.
                // The list itself, only when it changed: it can be thousands
                // of paths, far too many for the heartbeat.
                let generation = p.queue().generation();
                if saved_context.get() != generation {
                    saved_context.set(generation);
                    session::save_context(
                        &db,
                        p.queue().tracks().iter().map(|t| t.path.as_str()),
                        p.queue().resume_at(),
                    );
                }
                let cur_path = p.current().map(|t| t.path.to_string());
                let track_changed = *last_saved_path.borrow() != cur_path;
                if ticks % 10 == 0 || track_changed {
                    *last_saved_path.borrow_mut() = cur_path;
                    let _ = db.set_setting(
                        "mini.was_playing",
                        if p.is_playing() { "true" } else { "false" },
                    );
                    if let Ok(now) = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                    {
                        let _ = db.set_setting("mini.closed_at", &now.as_secs().to_string());
                    }
                    session::Session::save(
                        &db,
                        p.current().map(|t| t.path.as_str()),
                        p.position_ms(),
                        p.volume(),
                        p.shuffle(),
                        match p.repeat() {
                            tunante_core::RepeatMode::All => 1,
                            tunante_core::RepeatMode::One => 2,
                            tunante_core::RepeatMode::Off => 0,
                        },
                        // These already had their own settings keys, written
                        // from the cycle handlers. Going through Session too
                        // means one place writes them and one place reads them
                        // back, rather than two halves that can disagree.
                        ui.get_loop_count().max(0) as u32,
                        ui.get_fade_seconds().max(0) as u64,
                        // Where the track came from, so reopening lands on the
                        // same list (jjolmo, 2026-09-05).
                        scope_to_session(&played_scope_t.borrow()).as_deref(),
                    );
                }

                // The MPRIS side works out what actually changed; sending on
                // every tick would otherwise wake every listener on the bus
                // twice a second, which on a phone is battery.
                let (title, artist, album) = match p.current() {
                    Some(t) => (t.title.clone(), t.artist.clone(), t.album.clone()),
                    None => (String::new(), String::new(), String::new()),
                };
                // The tray's tooltip says what the lock screen would —
                // unless a volume scroll just claimed it for a moment.
                if vol_tooltip_hold.get() > 0 {
                    vol_tooltip_hold.set(vol_tooltip_hold.get() - 1);
                } else {
                    tray::set_tooltip(&if title.is_empty() {
                        "Tunante".to_string()
                    } else if artist.is_empty() {
                        title.clone()
                    } else {
                        format!("{title} — {artist}")
                    });
                }
                let _ = mpris_tx.send(mpris::Update {
                    title,
                    artist,
                    album,
                    duration_ms: p.duration_ms(),
                    position_ms: p.position_ms(),
                    playing: p.is_playing(),
                    has_track: p.current().is_some(),
                    volume: p.volume() as f64,
                    shuffle: p.shuffle(),
                    repeat: p.repeat(),
                });
            },
        );
    }

    // Not `ui.run()`: that returns as soon as the last window is closed, and
    // close-to-tray *hides* the only window — which the loop counts as closed,
    // so the process died the instant you closed to the tray. Showing the
    // window and running until an explicit `quit_event_loop()` (the close
    // handler calls it only when close-to-tray is off) keeps it alive in the
    // tray instead.
    ui.show()?;

    // Ctrl+P as a true global shortcut. Slint only delivers keys to whatever
    // holds keyboard focus, and navigating to a grid view destroys the focused
    // scope and leaves nothing focused — so a Slint-side handler misses the key
    // exactly where the user expects it. Hooking winit's window events catches
    // the key before Slint's focus dispatch, so it fires whenever the window
    // has OS focus regardless of the internal focus (or the lack of one).
    //
    // (This covers the window while it is up. A shortcut that works with the
    // window hidden in the tray would need an OS-level global shortcut, which on
    // Wayland means the desktop portal — a separate, compositor-dependent job.)
    {
        // on_winit_window_event is a no-op until the window is winit-backed,
        // and after show() alone it is not yet — the event loop must pump once
        // to create it. winit_window().await resolves when it exists, so we
        // register the hook from there.
        let weak = ui.as_weak();
        let deliver_drop = drop_handler(&ui, dbfile.clone(), library_dirty.clone(), dropped_tracks.clone());
        let spawned = slint::spawn_local(async move {
            use slint::winit_030::{winit, WinitWindowAccessor};
            use winit::event::{ElementState, WindowEvent};
            use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};

            let Some(ui) = weak.upgrade() else { return };
            if ui.window().winit_window().await.is_err() {
                return;
            }
            let weak = ui.as_weak();
            // Wayland drops come through the clipboard's data device (dnd.rs);
            // winit reports none there, so the arms below only fire elsewhere.
            #[cfg(target_os = "linux")]
            {
                let deliver = deliver_drop.clone();
                smithay_clipboard::set_drop_handler(move |ev| {
                    deliver(match ev {
                        smithay_clipboard::DropEvent::Hover(on) => dnd::Msg::Hover(on),
                        smithay_clipboard::DropEvent::Dropped(body) => {
                            dnd::Msg::Files(dnd::parse_uri_list(&body))
                        }
                    })
                });
            }
            // winit sends one DroppedFile per file; they are gathered and
            // handed over together once the burst has been processed.
            let dropped: std::rc::Rc<RefCell<Vec<PathBuf>>> = Default::default();
            let mods = std::rc::Rc::new(std::cell::Cell::new(ModifiersState::empty()));
            ui.window().on_winit_window_event(move |_win, event| {
                match event {
                    WindowEvent::HoveredFile(_) => deliver_drop(dnd::Msg::Hover(true)),
                    WindowEvent::HoveredFileCancelled => deliver_drop(dnd::Msg::Hover(false)),
                    WindowEvent::DroppedFile(path) => {
                        if dropped.borrow().is_empty() {
                            let (dropped, deliver) = (dropped.clone(), deliver_drop.clone());
                            slint::Timer::single_shot(std::time::Duration::ZERO, move || {
                                deliver(dnd::Msg::Files(std::mem::take(&mut *dropped.borrow_mut())));
                            });
                        }
                        dropped.borrow_mut().push(path.clone());
                    }
                    WindowEvent::Focused(has) => note_focus(*has),
                    WindowEvent::ModifiersChanged(m) => {
                        mods.set(m.state());
                    }
                    WindowEvent::KeyboardInput { event, .. } => {
                        if event.state == ElementState::Pressed
                            && mods.get().control_key()
                            && event.physical_key == PhysicalKey::Code(KeyCode::KeyP)
                        {
                            if let Some(ui) = weak.upgrade() {
                                ui.set_open_settings_tick(ui.get_open_settings_tick() + 1);
                            }
                            return slint::winit_030::EventResult::PreventDefault;
                        }
                    }
                    _ => {}
                }
                slint::winit_030::EventResult::Propagate
            });
        });
        if let Err(e) = spawned {
            eprintln!("[ctrlp] could not spawn winit hook task: {e}");
        }
    }

    slint::run_event_loop_until_quit()?;
    Ok(())
}

/// Where the library database lives.
///
/// `$XDG_DATA_HOME/tunante`, falling back to `~/.local/share`. Separate from
/// the desktop app's database on purpose: the two are independent libraries with
/// different paths on different machines.
/// Turn a `data:image/…;base64,…` URI into something Slint can draw.
///
/// Scaled down on the way in. A cover is often 1000² or larger, which is
/// 4 MB of RGBA for a square that is never shown bigger than the screen's
/// width — and holding the full-size decode is exactly the mistake that has
/// Amberol sitting at 3 GB with a thousand songs.
/// How small the blurred backdrop is kept.
///
/// It is only ever drawn stretched across the square behind the cover, and the
/// renderer's smooth scaling does most of the softening on the way up — so the
/// blur runs on a thumbnail instead of on 720 px, which is what makes it free.
/// Small enough to be a wash of the cover's colours, large enough not to read
/// as four coloured blocks.
const BACKDROP_SIDE: u32 = 48;

/// Decode a `data:` cover URI, scaled down to `max_side`.
fn decode_cover(data_uri: &str, max_side: u32) -> Option<image::DynamicImage> {
    use base64::Engine;

    let b64 = data_uri.split(",").nth(1)?;
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;

    let decoded = image::load_from_memory(&bytes).ok()?;
    Some(if decoded.width().max(decoded.height()) > max_side {
        decoded.thumbnail(max_side, max_side)
    } else {
        decoded
    })
}

fn to_slint_image(img: &image::DynamicImage) -> slint::Image {
    let rgba = img.to_rgba8();
    let mut buffer =
        slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(rgba.width(), rgba.height());
    buffer.make_mut_bytes().copy_from_slice(rgba.as_raw());
    slint::Image::from_rgba8(buffer)
}

/// The blurred backdrop behind a cover, for the "con fondo" fit.
///
/// That mode used to put the SAME cover behind itself — sharp, cropped to fill
/// and dimmed — so the artwork's edge landed on a slightly darker copy of its
/// own contents and there was no telling where the cover stopped. Blurring it
/// is what the mode was always described as doing; widgets.slint said as much
/// and could not do it, because Slint has no blur filter for content. (1.17
/// still has none: the only `blur` in its builtins belongs to BoxShadow, which
/// draws shadows.)
fn backdrop_of(img: &image::DynamicImage) -> slint::Image {
    let blurred = backdrop_pixels(img);
    let mut buffer =
        slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(blurred.width(), blurred.height());
    buffer.make_mut_bytes().copy_from_slice(blurred.as_raw());
    slint::Image::from_rgba8(buffer)
}

/// The backdrop's pixels, before they become a `slint::Image` — split out so a
/// test can look at them, because "is it actually blurred" is not a question
/// you can ask a `slint::Image`.
fn backdrop_pixels(img: &image::DynamicImage) -> image::RgbaImage {
    let small = img.thumbnail(BACKDROP_SIDE, BACKDROP_SIDE).to_rgba8();
    // Sigma on a 48 px thumbnail, so it is worth a lot more than it looks —
    // and the renderer softens it further stretching it up to the panel.
    // Picked by rendering 2/3/4/6 and looking: below 4 the backdrop starts
    // showing form again, and form behind the cover is the whole thing this
    // exists to stop. 4 is as sharp as it can be and still read as colour.
    image::imageops::fast_blur(&small, 4.0)
}

/// Fetch and show the cover of whatever is playing, or clear it.
fn refresh_artwork(ui: &AppWindow, path: Option<&str>, max_side: u32) {
    let (art, backdrop) = load_artwork(path, max_side).unwrap_or_default();
    ui.set_now_art(art);
    ui.set_now_backdrop(backdrop);
}

/// The cover for a track path, decoded and scaled — the same lookup the
/// playing tab uses, as a value, so the carousel's neighbour cards can have
/// theirs too.
/// The cover and its blurred backdrop, from one decode. Both or neither: the
/// backdrop is made from the same pixels, so there is no case where a cover
/// arrives without one.
fn load_artwork(path: Option<&str>, max_side: u32) -> Option<(slint::Image, slint::Image)> {
    let uri = path.and_then(|p| {
        let real = tunante_core::vgm_path::parse_vgm_path(p).0.to_string();
        // A remote track has embedded art only once cached; the mirror holds
        // no file for it otherwise.
        if netui::is_remote(&real) && !std::path::Path::new(&real).is_file() {
            return None;
        }
        tunante_helper::artwork(std::path::Path::new(&real), std::time::Duration::from_secs(5))
    })?;
    let img = decode_cover(&uri, max_side)?;
    Some((to_slint_image(&img), backdrop_of(&img)))
}

/// Portadas de carpeta ya decodificadas y escaladas.
///
/// Grid thumbnails, small on purpose: a card is drawn a few centimetres wide,
/// and 160 px keeps a thousand of them near a hundred megs rather than two.
const ART_SIDE: u32 = 160;
/// Big enough that a whole grid's covers stay cached, so navigating and
/// filtering never re-decode. Cheap: a `slint::Image` clone shares its pixel
/// buffer, so a cached cover and the card showing it are the same bytes.
const ART_CACHE: usize = 8192;

/// The grid's cover for one card. A cache hit paints immediately; a miss paints
/// blank, remembers where the card is, and asks the worker to decode it —
/// [`refresh_library`] wires the answer back through the timer.
/// The first track in a folder whose format can carry embedded cover art
/// (MP3/FLAC/…), for the grid's art fallback. Chiptune formats are skipped on
/// purpose: they never embed art, so probing them would spawn the decoder for
/// nothing across a whole console's worth of folders.
fn first_embedded_art_candidate(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    const RICH: &[&str] = &[
        "mp3", "flac", "ogg", "oga", "m4a", "mp4", "opus", "wav", "aac", "wma",
    ];
    let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .is_some_and(|e| RICH.contains(&e.as_str()))
        })
        .collect();
    files.sort();
    files.into_iter().next()
}

fn grid_art(views: &Views, dir: &str, line: usize, col: usize) -> slint::Image {
    if dir.is_empty() {
        return slint::Image::default();
    }
    if let Some((_, img)) = views.art.borrow().iter().find(|(k, _)| k == dir) {
        return img.clone();
    }
    views
        .art_pos
        .borrow_mut()
        .entry(dir.to_string())
        .or_default()
        .push((line, col));
    // Requested once and remembered: a rebuild re-uses the pending request
    // rather than flooding the worker with the same folder again.
    if views.art_seen.borrow_mut().insert(dir.to_string()) {
        let _ = views.art_req.send(dir.to_string());
    }
    slint::Image::default()
}

/// Everything `refresh_library` writes into.
///
/// A bundle rather than five loose parameters: they always travel together, and
/// threading them one by one through every closure that can change the screen was
/// already five clones per closure before the playlists arrived.
#[derive(Clone)]
struct Views {
    rows: Rc<VecModel<LibraryRow>>,
    grid: Rc<VecModel<GridLine>>,
    playlists: Rc<VecModel<PlaylistRow>>,
    all_playlists: Rc<VecModel<PlaylistRow>>,
    art: Rc<RefCell<Vec<(String, slint::Image)>>>,
    // Async grid cover art — see where the worker is spawned.
    art_req: std::sync::mpsc::Sender<String>,
    art_seen: Rc<RefCell<std::collections::HashSet<String>>>,
    art_pos: Rc<RefCell<std::collections::HashMap<String, Vec<(usize, usize)>>>>,
    art_lines: Rc<RefCell<Vec<Rc<VecModel<GridCell>>>>>,
}

/// "1 pista" y no "1 pistas", igual que en la biblioteca.
fn playlist_subtitle(n: i64) -> String {
    if n == 1 {
        tunante_core::i18n::tr("1 pista")
    } else {
        tunante_core::i18n::tr("{} pistas").replace("{}", &n.to_string())
    }
}

/// Refill both playlist models from the database.
///
/// `all` is never filtered; `playlists` honours the search box.
/// The two playlist models (visible + all), without the rest of Views —
/// for callers that only changed a playlist's contents.
fn refresh_playlists_models(
    db: &Database,
    visible: &VecModel<PlaylistRow>,
    all_pl: &VecModel<PlaylistRow>,
) {
    let all = db.get_playlists().unwrap_or_default();
    let rows: Vec<PlaylistRow> = all
        .iter()
        .map(|p| PlaylistRow {
            id: SharedString::from(p.id.as_str()),
            name: SharedString::from(p.name.as_str()),
            subtitle: SharedString::from(playlist_subtitle(p.track_count)),
        })
        .collect();
    visible.set_vec(rows.clone());
    all_pl.set_vec(rows);
}

fn refresh_playlists(db: &Database, views: &Views, filter: &str) {
    let all = db.get_playlists().unwrap_or_default();
    let row = |p: &tunante_core::db::models::Playlist| PlaylistRow {
        id: SharedString::from(p.id.as_str()),
        name: SharedString::from(p.name.as_str()),
        subtitle: SharedString::from(playlist_subtitle(p.track_count)),
    };

    views.all_playlists.set_vec(all.iter().map(row).collect::<Vec<_>>());

    let needle = library::plegar(filter);
    let visible: Vec<PlaylistRow> = all
        .iter()
        .filter(|p| needle.is_empty() || library::plegar(&p.name).contains(&needle))
        .map(row)
        .collect();
    views.playlists.set_vec(visible);
}

/// Rebuild whatever the library tab should be showing right now.
///
/// One place decides between the four views and, inside the two grid ones and
/// Listas, between a grid of cards, a list of playlists and a list of tracks.
/// Every path that can change what is on screen — switching view, tapping into a
/// console, opening a playlist, coming back, turning the phone — goes through
/// here, so none of them can disagree with the others.
fn refresh_library(
    ui: &AppWindow,
    tree: &Rc<RefCell<library::Tree>>,
    db: &Rc<Database>,
    views: &Views,
) {
    let (rows_model, grid_model) = (&views.rows, &views.grid);
    let t = tree.borrow();
    let mode = t.mode;

    // Which console we are inside, for the sidebar's highlight. Set before the
    // Listas branch returns, so leaving Consolas clears it rather than leaving
    // a console lit under a different view.
    ui.set_library_console_id(SharedString::from(
        if mode == library::Mode::Consoles {
            t.nav
                .first()
                .map(|k| k.trim_start_matches("consola:"))
                .unwrap_or("")
        } else {
            ""
        },
    ));

    // Siempre, no sólo en el modo Listas: el selector de «añadir a una lista» se
    // abre desde el árbol y desde las rejillas, y si el modelo sólo se llenase
    // al visitar Listas saldría vacío para quien no haya pasado por allí. Es una
    // consulta sobre una tabla de un puñado de filas, contra un toque que ya
    // hace consultas de carpeta.
    refresh_playlists(db, views, &t.filter);

    if mode == library::Mode::Playlists {
        ui.set_library_grid(false);
        grid_model.set_vec(Vec::new());

        match t.nav.first() {
            // El listado de listas.
            None => {
                ui.set_showing_playlists(true);
                ui.set_playlist_open(false);
                ui.set_library_crumb(SharedString::from(""));
                ui.set_playlist_count(0);
                rows_model.set_vec(Vec::new());
                ui.set_library_total(views.playlists.row_count() as i32);
            }
            // Dentro de una lista.
            Some(id) => {
                ui.set_showing_playlists(false);
                ui.set_playlist_open(true);
                // El nombre en las migas es lo que convierte la tira de volver
                // que ya existe en el botón "atrás" de esta vista.
                let name = db
                    .get_playlist(id)
                    .ok()
                    .flatten()
                    .map(|p| p.name)
                    .unwrap_or_default();
                ui.set_library_crumb(SharedString::from(name.as_str()));

                let tracks = db.get_playlist_tracks(id).unwrap_or_default();
                ui.set_playlist_count(tracks.len() as i32);

                let mut rows = library::playlist_rows(&tracks);
                let needle = library::plegar(&t.filter);
                if !needle.is_empty() {
                    rows.retain(|r| library::plegar(&r.label).contains(&needle));
                }
                rows_model.set_vec(to_ui_rows(&rows));
                ui.set_library_total(rows.len() as i32);
            }
        }
        return;
    }

    // Fuera del modo Listas ninguna de las dos puede quedar encendida: es lo que
    // mantiene excluyentes las ramas de lista del .slint.
    ui.set_showing_playlists(false);
    ui.set_playlist_open(false);

    ui.set_library_crumb(SharedString::from(t.crumb()));

    match t.grid(db, mode) {
        Some(cells) => {
            let columns = ui.get_library_columns().max(1) as usize;
            let total = cells.len();
            // A fresh grid: forget which cards were waiting on which cover.
            views.art_pos.borrow_mut().clear();
            let mut line_models: Vec<Rc<VecModel<GridCell>>> = Vec::new();
            let lines: Vec<GridLine> = cells
                .chunks(columns)
                .enumerate()
                .map(|(li, chunk)| {
                    let mut fila: Vec<GridCell> = chunk
                        .iter()
                        .enumerate()
                        .map(|(ci, c)| GridCell {
                            title: SharedString::from(c.title.as_str()),
                            subtitle: SharedString::from(c.subtitle.as_str()),
                            path: SharedString::from(c.path.as_str()),
                            // Cache hit paints now; a miss paints blank and asks
                            // the worker, filled in place when it answers.
                            art: grid_art(views, &c.art_dir, li, ci),
                            console: SharedString::from(c.console.as_str()),
                            playing: false,
                        })
                        .collect();
                    // The last line is padded to full width. The cells are drawn
                    // as nothing and take no touches, and they are what lets the
                    // ListView keep every line the same height — which is the
                    // condition for it to virtualise at all.
                    while fila.len() < columns {
                        fila.push(GridCell::default());
                    }
                    let m = Rc::new(VecModel::from(fila));
                    line_models.push(m.clone());
                    GridLine { cells: ModelRc::from(m) }
                })
                .collect();
            *views.art_lines.borrow_mut() = line_models;
            grid_model.set_vec(lines);
            rows_model.set_vec(Vec::new());
            ui.set_library_grid(true);
            ui.set_library_total(total as i32);
        }
        None => {
            let rows = match mode {
                library::Mode::Tree => t.rows_for(db, mode),
                _ => t.grid_tracks(db, mode),
            };
            rows_model.set_vec(to_ui_rows(&rows));
            grid_model.set_vec(Vec::new());
            ui.set_library_grid(false);
            ui.set_library_total(rows.len() as i32);
        }
    }
}

/// Everything of one console, across the whole library.
fn tracks_of_console(
    db: &Database,
    roots: &[PathBuf],
    console: &str,
) -> Vec<tunante_core::db::models::Track> {
    roots
        .iter()
        .flat_map(|r| db.get_tracks_by_folder(&r.to_string_lossy()).unwrap_or_default())
        .filter(|t| library::console_key(t) == console)
        .collect()
}

/// Every track of one game, wherever on disk it turned out to be.
///
/// Not `get_tracks_by_folder`: the whole point of the Games tab is that a game
/// is an album tag, so its tracks can be spread over several directories or
/// share one with another game.
fn tracks_of_game(
    db: &Database,
    roots: &[PathBuf],
    game: &str,
) -> Vec<tunante_core::db::models::Track> {
    let all: Vec<_> = roots
        .iter()
        .flat_map(|r| db.get_tracks_by_folder(&r.to_string_lossy()).unwrap_or_default())
        .collect();
    tunante_core::games::tracks_of(&all, game)
        .into_iter()
        .cloned()
        .collect()
}

/// Put a whole playlist at the end of the queue, without starting anything.
///
/// Deliberately not `enqueue_all`: that one starts playing when the player is
/// idle, and neither of the two buttons that land here promises more than to add.
fn enqueue_playlist(
    db: &Database,
    player: &Rc<RefCell<Option<player::Player>>>,
    queue_model: &Rc<VecModel<QueueRow>>,
    playlist_id: &str,
) {
    let tracks = db.get_playlist_tracks(playlist_id).unwrap_or_default();
    if tracks.is_empty() {
        return;
    }
    if let Some(p) = player.borrow_mut().as_mut() {
        p.enqueue_many(tracks);
        refresh_queue(p, &queue_model);
    }
}

/// Resolve a row's path and put whatever it holds into a playlist.
///
/// Shared by "add to that one" and "add to a new one", which differ only in
/// where the playlist id comes from.
#[allow(clippy::too_many_arguments)]
fn add_to_playlist(
    ui: &AppWindow,
    db: &Rc<Database>,
    tree: &Rc<RefCell<library::Tree>>,
    views: &Views,
    roots: &[PathBuf],
    path: &str,
    deep: bool,
    playlist_id: &str,
) {
    let tracks = tracks_for_path(db, roots, path, deep);
    if tracks.is_empty() {
        return;
    }
    let ids: Vec<String> = tracks.into_iter().map(|t| t.id).collect();
    if let Err(e) = db.add_tracks_to_playlist(playlist_id, &ids) {
        eprintln!("no se pudo añadir a la lista: {e}");
        return;
    }
    // Los recuentos del listado y del selector han cambiado, y si resulta que
    // estamos dentro de esa misma lista, también sus filas.
    refresh_library(ui, tree, db, views);
}

/// What a row's `path` actually stands for, as tracks.
///
/// Shared by "add to the queue" and "add to a playlist", which have to agree on
/// this to the letter: everything below is an encoding the views invented, and
/// two copies of it would drift the first time one of them was fixed.
///
/// `deep` only means anything for a real directory. Empty means nothing matched.
fn tracks_for_path(
    db: &Database,
    roots: &[PathBuf],
    path: &str,
    deep: bool,
) -> Vec<tunante_core::db::models::Track> {
    // The index views build rows whose `path` is not a path at all:
    // `consola:nes` for a console, `nes\u{1}/ruta/al/juego` for one of its games
    // — the console has to be in the key because a folder holding both .spc rips
    // and mp3s appears under two of them — and `juego:Nombre` for a game of the
    // Games tab, which is an album tag and may not correspond to any directory.
    // Those are resolved here rather than in the view, so this is the only place
    // that knows the encoding.
    if let Some(consola) = path.strip_prefix("consola:") {
        return tracks_of_console(db, roots, consola);
    }
    if let Some(juego) = path.strip_prefix("juego:") {
        return tracks_of_game(db, roots, juego);
    }
    if let Some(artista) = path.strip_prefix("artista:") {
        let all: Vec<_> = roots
            .iter()
            .flat_map(|r| db.get_tracks_by_folder(&r.to_string_lossy()).unwrap_or_default())
            .collect();
        return tunante_core::artists::tracks_of(&all, artista).into_iter().cloned().collect();
    }
    if let Some((consola, dir)) = path.split_once('\u{1}') {
        return db
            .get_tracks_by_folder(dir)
            .unwrap_or_default()
            .into_iter()
            .filter(|t| library::console_key(t) == consola)
            .collect();
    }

    // `is_folder` on a row does not mean "directory". A file with several
    // subsongs — an .nsf, a .gsflib — is shown as a folder too, because to
    // whoever is listening that is what it is. Its `path` is the file. So ask
    // the filesystem rather than trusting the flag.
    let on_disk = std::path::Path::new(path);
    let mut tracks = if on_disk.is_dir() {
        // Already the recursive answer: the query matches `path LIKE 'folder/%'`.
        let mut all = db.get_tracks_by_folder(path).unwrap_or_default();
        if !deep {
            let prefix = format!("{}/", path.trim_end_matches('/'));
            all.retain(|t| {
                // On the real file: a subsong's `#n` suffix does not change
                // which directory it lives in.
                let real = tunante_core::vgm_path::parse_vgm_path(&t.path).0;
                real.strip_prefix(prefix.as_str())
                    .is_some_and(|rest| !rest.contains('/'))
            });
        }
        all
    } else {
        // A file, with or without subsongs. Take the whole thing: holding an
        // .nsf and getting one of its forty tunes would be a surprise. Its
        // siblings in the directory are filtered out by comparing real paths.
        let parent = on_disk
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        let mut mine: Vec<_> = db
            .get_tracks_by_folder(&parent)
            .unwrap_or_default()
            .into_iter()
            .filter(|t| tunante_core::vgm_path::parse_vgm_path(&t.path).0 == path)
            .collect();
        mine.sort_by_key(|t| tunante_core::vgm_path::parse_vgm_path(&t.path).1.unwrap_or(0));
        mine
    };

    if tracks.is_empty() {
        if let Ok(Some(t)) = db.get_track_by_path(path) {
            tracks.push(t);
        }
    }

    tracks
}

/// Put a batch at the end of the queue, and start it if nothing was playing.
///
/// Shared by every path that adds more than one track — a folder, a console,
/// one game of a console — so they all behave the same when the player is idle.
fn enqueue_all(
    ui: &AppWindow,
    player: &Rc<RefCell<Option<player::Player>>>,
    queue_model: &Rc<VecModel<QueueRow>>,
    tracks: Vec<tunante_core::db::models::Track>,
) {
    if tracks.is_empty() {
        return;
    }
    if let Some(p) = player.borrow_mut().as_mut() {
        p.enqueue_many(tracks);
        // Nothing was playing, so the first of them becomes the track.
        if p.current().is_none() {
            let _ = p.next();
            push_now_playing(ui, p);
        }
        refresh_queue(p, &queue_model);
    }
}

/// One "Convertir a MP3" from menu to closed sheet: a single track, or the
/// selection into a folder of its own.
struct ConvertJob {
    /// One per track; each `out` is filled in when the save dialog answers.
    requests: Vec<tunante_helper::export::ExportRequest>,
    /// What "Mostrar en la carpeta" selects: the file, or the new folder.
    target: std::path::PathBuf,
    /// The save dialog, while it is open.
    saving: Option<std::sync::mpsc::Receiver<Option<std::path::PathBuf>>>,
    /// The worker, once it runs.
    events: Option<std::sync::mpsc::Receiver<ConvertEvent>>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Which track the worker is on.
    current: usize,
    /// Tracks that failed, with why; the rest carry on.
    failures: Vec<(String, String)>,
    /// Remote inputs are downloaded through it before encoding.
    net: Option<netlink::NetCache>,
}

enum ConvertEvent {
    Started(usize),
    Progress(f32),
    Failed(usize, String),
    Finished { cancelled: bool },
}

/// What converting one track needs: where it is, how long it plays, and every
/// tag the library has for it.
fn export_request(
    t: &tunante_core::db::models::Track,
    loops: u32,
    fade_ms: u64,
    vgm_loop_count: Option<f64>,
) -> tunante_helper::export::ExportRequest {
    let title = if t.title.trim().is_empty() { library::file_label(&t.path) } else { t.title.clone() };
    tunante_helper::export::ExportRequest {
        path: t.path.clone(),
        duration_hint_ms: t.duration_ms,
        loops,
        fade_ms,
        vgm_loop_count,
        title,
        artist: t.artist.clone(),
        album_artist: t.album_artist.clone(),
        // A rip's album tag is often empty where the library knows the game.
        album: if t.album.trim().is_empty() { t.game.clone() } else { t.album.clone() },
        track: t.track_number.filter(|&n| n > 0).map(|n| n as u32),
        disc: t.disc_number.filter(|&n| n > 0).map(|n| n as u32),
        ..Default::default()
    }
}

/// The folder several tracks are offered to go into: the album they all
/// share, or a plain count when they do not share one.
fn batch_folder_name(requests: &[tunante_helper::export::ExportRequest]) -> String {
    let album = &requests[0].album;
    if !album.trim().is_empty() && requests.iter().all(|r| &r.album == album) {
        album.clone()
    } else {
        format!("Tunante - {}", library::pistas(requests.len()))
    }
}

/// Each track's file inside the batch folder: its place in the selection
/// first, so the folder sorts the way the list did.
fn batch_file_name(position: usize, total: usize, title: &str) -> String {
    let width = total.to_string().len().max(2);
    format!("{:0width$} - {}.mp3", position + 1, safe_file_name(title))
}

/// One tick of a conversion: the save dialog's answer, then the worker's
/// progress and ending. `false` once there is nothing left to watch.
fn drain_convert(ui: &AppWindow, job: &RefCell<Option<ConvertJob>>, db: &Database) -> bool {
    let mut slot = job.borrow_mut();
    let Some(j) = slot.as_mut() else { return false };
    let total = j.requests.len();

    if let Some(rx) = &j.saving {
        match rx.try_recv() {
            Err(std::sync::mpsc::TryRecvError::Empty) => return true,
            // Cancelled dialog, or it died: nothing happens.
            Ok(None) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                *slot = None;
                return false;
            }
            Ok(Some(chosen)) => {
                j.saving = None;
                // Nothing but the cache writes into the mirror (its startup
                // reconciliation moves strays to .orphans).
                if tunante_core::netroot::is_in_mirror(&chosen) {
                    ui.set_convert_heading(tunante_core::i18n::tr("No se pudo convertir").into());
                    ui.set_convert_detail(chosen.to_string_lossy().to_string().into());
                    ui.set_convert_message(
                        tunante_core::i18n::tr("No se puede guardar dentro de la caché de las carpetas de red").into(),
                    );
                    ui.set_convert_progress(0.0);
                    ui.set_convert_state(2);
                    ui.set_converting(true);
                    return false;
                }
                if let Some(dir) = chosen.parent() {
                    let _ = db.set_setting("convert_last_dir", &dir.to_string_lossy());
                }
                if total == 1 {
                    j.requests[0].out = chosen.clone();
                } else {
                    if let Err(e) = std::fs::create_dir_all(&chosen) {
                        ui.set_convert_heading(tunante_core::i18n::tr("No se pudo convertir").into());
                        ui.set_convert_detail(chosen.to_string_lossy().to_string().into());
                        ui.set_convert_message(e.to_string().into());
                        ui.set_convert_progress(0.0);
                        ui.set_convert_state(2);
                        ui.set_converting(true);
                        return false;
                    }
                    for (i, r) in j.requests.iter_mut().enumerate() {
                        r.out = chosen.join(batch_file_name(i, total, &r.title));
                    }
                }
                j.target = chosen;

                let (tx, rx) = std::sync::mpsc::channel();
                let (requests, cancel, net) = (j.requests.clone(), j.cancel.clone(), j.net.clone());
                std::thread::spawn(move || {
                    use tunante_helper::export::{export_mp3, ExportError};
                    for (i, request) in requests.iter().enumerate() {
                        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                            break;
                        }
                        let _ = tx.send(ConvertEvent::Started(i));
                        // A remote input is fetched whole first and held until
                        // its encode ends.
                        let _lease = match netlink::materialise(net.as_ref(), &request.path, &cancel) {
                            Ok(lease) => lease,
                            Err(_) if cancel.load(std::sync::atomic::Ordering::Relaxed) => break,
                            Err(e) => {
                                let _ = tx.send(ConvertEvent::Failed(i, e));
                                continue;
                            }
                        };
                        let progress = tx.clone();
                        match export_mp3(request, &cancel, |p| {
                            let _ = progress.send(ConvertEvent::Progress(p));
                        }) {
                            Ok(()) => {}
                            Err(ExportError::Cancelled) => break,
                            Err(ExportError::Failed(e)) => {
                                let _ = tx.send(ConvertEvent::Failed(i, e));
                            }
                        }
                    }
                    let cancelled = cancel.load(std::sync::atomic::Ordering::Relaxed);
                    let _ = tx.send(ConvertEvent::Finished { cancelled });
                });
                j.events = Some(rx);
                ui.set_convert_heading(tunante_core::i18n::tr("Convirtiendo a MP3…").into());
                ui.set_convert_message(SharedString::new());
                ui.set_convert_state(0);
                ui.set_converting(true);
            }
        }
    }

    let Some(rx) = &j.events else { return true };
    loop {
        match rx.try_recv() {
            Ok(ConvertEvent::Started(i)) => {
                j.current = i;
                let title = &j.requests[i].title;
                if total == 1 {
                    ui.set_convert_detail(title.as_str().into());
                    // Unknown until the encoder's first line says otherwise.
                    ui.set_convert_progress(-1.0);
                } else {
                    ui.set_convert_detail(format!("{} / {} · {title}", i + 1, total).into());
                    ui.set_convert_progress(i as f32 / total as f32);
                }
            }
            Ok(ConvertEvent::Progress(p)) => {
                ui.set_convert_progress((j.current as f32 + p) / total as f32);
            }
            Ok(ConvertEvent::Failed(i, e)) => j.failures.push((j.requests[i].title.clone(), e)),
            Ok(ConvertEvent::Finished { cancelled: true }) => {
                ui.set_converting(false);
                *slot = None;
                return false;
            }
            Ok(ConvertEvent::Finished { cancelled: false }) => {
                j.events = None;
                let all_failed = j.failures.len() == total;
                ui.set_convert_heading(
                    tunante_core::i18n::tr(if all_failed { "No se pudo convertir" } else { "Convertido a MP3" })
                        .into(),
                );
                ui.set_convert_detail(j.target.to_string_lossy().to_string().into());
                ui.set_convert_progress(1.0);
                ui.set_convert_state(if all_failed { 2 } else { 1 });
                let message = match j.failures.as_slice() {
                    [] => String::new(),
                    [(_, e)] if total == 1 => e.clone(),
                    failures => {
                        let mut m = tunante_core::i18n::tr("No se pudieron convertir {} de {}:")
                            .replacen("{}", &failures.len().to_string(), 1)
                            .replacen("{}", &total.to_string(), 1);
                        for (title, e) in failures {
                            m.push_str(&format!("\n{title}: {e}"));
                        }
                        m
                    }
                };
                ui.set_convert_message(message.into());
                // Kept for "Mostrar en la carpeta"; the sheet's Cerrar ends it.
                return false;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => return true,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                ui.set_converting(false);
                *slot = None;
                return false;
            }
        }
    }
}

/// A title as a file name on any of the three systems: their forbidden
/// characters become `_`, and trailing dots and spaces go (Windows drops
/// them silently, which would change the name under the user's feet).
fn safe_file_name(title: &str) -> String {
    let cleaned: String = title
        .chars()
        .map(|c| if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() { '_' } else { c })
        .collect();
    let cleaned = cleaned.trim().trim_end_matches(['.', ' ']).to_string();
    if cleaned.is_empty() { "track".to_string() } else { cleaned }
}

/// The rows the library list is drawing right now, back in library terms.
fn from_ui_rows(model: &VecModel<LibraryRow>) -> Vec<library::Row> {
    model
        .iter()
        .map(|r| library::Row {
            label: r.title.to_string(),
            detail: r.subtitle.to_string(),
            depth: r.depth.max(0) as usize,
            is_folder: r.is_folder,
            expanded: r.expanded,
            path: r.path.to_string(),
        })
        .collect()
}

/// Which list the library is showing, as far as the queue cares: the tree is
/// one list whatever its search says (a search in it is that list narrowed,
/// clearing it returns to the folder), and each grid level is its own.
/// Playlists never get this far: their queue is the whole playlist, never the
/// filtered rows, so there is nothing for a search to change.
fn library_key(t: &library::Tree) -> String {
    match t.mode {
        library::Mode::Tree => "tree".to_string(),
        m => format!("{}|{}", m as u8, t.nav.join("\u{1f}")),
    }
}

/// Keep the queue what the library list it was played from shows, as the
/// search above it changes. The library's side of `follow_table`.
///
/// Only while the queue is still that list's: same view, and not replaced
/// since by anything else (the generation says so).
fn follow_library(
    ui: &AppWindow,
    tree: &RefCell<library::Tree>,
    db: &Database,
    rows_model: &VecModel<LibraryRow>,
    player: &RefCell<Option<player::Player>>,
    lib_ctx: &RefCell<Option<(String, u64)>>,
) {
    let t = tree.borrow();
    if t.mode == library::Mode::Playlists {
        return;
    }
    let key = library_key(&t);
    let mut ctx = lib_ctx.borrow_mut();
    let Some((k, generation)) = ctx.as_ref() else { return };
    let mut guard = player.borrow_mut();
    let Some(p) = guard.as_mut() else { return };
    if *k != key || p.queue().generation() != *generation {
        return;
    }
    let reference = p.queue().current().or(p.current()).cloned();
    let new = if t.mode == library::Mode::Tree && ui.get_search().trim().is_empty() {
        // Back to the tree: the list is the playing track's folder, as the
        // tree draws it.
        let Some(r) = &reference else { return };
        let folder = std::path::Path::new(tunante_core::vgm_path::parse_vgm_path(&r.path).0)
            .parent()
            .map(|d| d.to_string_lossy().to_string())
            .unwrap_or_default();
        library::folder_context(db, &folder)
    } else {
        library::context_for(&from_ui_rows(rows_model), &t.all_tracks(db), "", false)
    };
    match library::place_in(&new, p.queue().tracks(), reference.as_ref(), p.queue().resume_at()) {
        library::Place::At(id) => p.adopt_context(new, &id),
        library::Place::ResumeAt(k) => p.replace_context_resuming_at(new, k),
        library::Place::Fresh => p.set_tracks(new),
    }
    *ctx = Some((key, p.queue().generation()));
}

fn to_ui_rows(rows: &[library::Row]) -> Vec<LibraryRow> {
    rows.iter()
        .map(|r| {
            let (kind, state, state_text) = netview::library_state(&r.path, r.depth, r.is_folder);
            LibraryRow {
                title: SharedString::from(r.label.as_str()),
                subtitle: SharedString::from(r.detail.as_str()),
                depth: r.depth as i32,
                is_folder: r.is_folder,
                expanded: r.expanded,
                path: SharedString::from(r.path.as_str()),
                kind,
                state,
                state_text: SharedString::from(state_text),
            }
        })
        .collect()
}

/// Push a DSP config into the engine and remember it — the two halves of
/// every equalizer gesture.
fn store_dsp(
    db: &Database,
    player: &Rc<RefCell<Option<player::Player>>>,
    cfg: &tunante_core::dsp::DspConfig,
) {
    if let Some(p) = player.borrow_mut().as_mut() {
        cfg.apply_to(p.engine_mut().dsp());
    }
    if let Ok(json) = serde_json::to_string(cfg) {
        let _ = db.set_setting("dsp_config", &json);
    }
}

/// A human summary of the active DSP chain — the old panel's status line.
fn dsp_status(cfg: &tunante_core::dsp::DspConfig) -> String {
    let mut on: Vec<String> = Vec::new();
    if cfg.eq_enabled {
        on.push(tunante_core::i18n::tr("ecualizador"));
    }
    if cfg.preamp_db.abs() > 0.01 {
        on.push(tunante_core::i18n::tr("preamplificador"));
    }
    if cfg.width != 1.0 {
        on.push(tunante_core::i18n::tr("anchura estéreo"));
    }
    if cfg.mono {
        on.push(tunante_core::i18n::tr("mono"));
    }
    if cfg.balance.abs() > 0.001 {
        on.push(tunante_core::i18n::tr("balance"));
    }
    if cfg.limiter {
        on.push(tunante_core::i18n::tr("limitador"));
    }
    if on.is_empty() {
        tunante_core::i18n::tr("En el motor: nada activo — el audio no se toca.")
    } else {
        tunante_core::i18n::tr("En el motor: {} (cadena: eq → anchura → mono → balance → preamp → limitador).")
            .replace("{}", &on.join(" · "))
    }
}

fn get_bool_setting(db: &Database, key: &str, default: bool) -> bool {
    db.get_setting(key)
        .ok()
        .flatten()
        .map(|v| v == "true")
        .unwrap_or(default)
}

fn rating_priority_label(raw: Option<&str>) -> String {
    tunante_core::i18n::tr(match raw {
        Some("file,folder,db") => "fichero primero",
        Some("folder,file,db") => "carpeta primero",
        _ => "BD manda",
    })
}

fn tray_click_label(a: &str) -> String {
    tunante_core::i18n::tr(match a {
        "play_pause" => "reproducir/pausa",
        "stop" => "stop",
        "next_track" => "siguiente",
        "next_track_with_fade" => "siguiente con fundido",
        _ => "mostrar/ocultar",
    })
}

fn tray_style_label(style: u8) -> String {
    tunante_core::i18n::tr(match style {
        1 => "simbólico",
        2 => "logo",
        _ => "sistema",
    })
}

fn theme_mode_label(mode: u8) -> String {
    tunante_core::i18n::tr(match mode {
        1 => "claro",
        2 => "sistema",
        _ => "oscuro",
    })
}

/// What the output row shows. Device names are ALSA/Pulse strings that can
/// run to a hundred characters; the row elides, but a hard cap keeps the
/// label from eating the whole width first.
fn output_label(stored: &str) -> String {
    if stored == "system" {
        return tunante_core::i18n::tr("sistema");
    }
    let mut label: String = stored.chars().take(34).collect();
    if label.len() < stored.len() {
        label.push('…');
    }
    label
}

/// The desktop table's world: the whole library once, then whatever the
/// current filter and sort make of it. `all` is read from the database the
/// first time the pane exists and reused after — a rescan refreshes it the
/// next time the app starts, which is the same freshness the tree's indexes
/// live with.
/// What the desktop table is narrowed to. The old desktop showed every kind
/// of collection in the one powerful table — playlists and consoles included
/// — and the grande shell does the same: this is what makes the sidebar's
/// lists and consoles land in columns-and-sorting instead of the phone grid.
// Debug is for the tests' assert_eq!, which prints the two scopes when they
// disagree — without it a failure says only "left != right".
#[derive(Clone, Debug, Default, PartialEq)]
enum Scope {
    #[default]
    Library,
    Faved,
    Folder(String),
    Console(String),
    /// Ordered track ids, plus the playlist id for the sidebar highlight.
    Playlist { ids: Vec<String>, id: String },
    /// The user queue, by ordered path (the queue is player state, snapshotted
    /// on open and refreshed by the timer while it is the table's scope).
    Queue { paths: Vec<String> },
    /// One game, by its name — every track `tunante_core::games` groups under it.
    Game(String),
    /// One artist, by name — every track `tunante_core::artists` files under it.
    Artist(String),
    /// One album, by its tag — every track whose `album` field matches.
    ///
    /// Not the sidebar's "Álbumes", which groups by the folder a file sits in
    /// and is a [`Scope::Folder`]. This is what the table's Álbum column
    /// actually shows, and the two disagree whenever a disc is split across
    /// folders or one folder holds two discs.
    Album(String),
    /// A folder played from the tree. Scoped like [`Scope::Folder`] everywhere,
    /// but the track name in the transport goes back to the tree, on the
    /// track, rather than to the table.
    Tree(String),
}

impl Scope {
    /// (kind, id) for the sidebar to know what to light up.
    fn tag(&self) -> (&'static str, &str) {
        match self {
            Scope::Folder(_) | Scope::Tree(_) => ("folder", ""),
            Scope::Console(id) => ("console", id),
            Scope::Playlist { id, .. } => ("playlist", id),
            Scope::Queue { .. } => ("queue", ""),
            Scope::Game(_) => ("game", ""),
            Scope::Artist(_) => ("artist", ""),
            Scope::Album(_) => ("album", ""),
            _ => ("", ""),
        }
    }
}

/// The played scope as the session stores it: `kind:payload`, or None for
/// the whole library (nothing to reopen).
fn scope_to_session(scope: &Scope) -> Option<String> {
    Some(match scope {
        Scope::Library => return None,
        Scope::Faved => "faved".to_string(),
        Scope::Folder(p) => format!("folder:{p}"),
        Scope::Tree(p) => format!("tree:{p}"),
        Scope::Console(id) => format!("console:{id}"),
        Scope::Playlist { id, .. } => format!("playlist:{id}"),
        Scope::Queue { .. } => "queue".to_string(),
        Scope::Game(name) => format!("game:{name}"),
        Scope::Artist(name) => format!("artist:{name}"),
        Scope::Album(name) => format!("album:{name}"),
    })
}

/// Back from the session string. Playlists reload their ids; a playlist or a
/// folder that no longer exists gives None, and the caller stays on the
/// library rather than opening an empty table.
fn scope_from_session(s: &str, db: &Database) -> Option<Scope> {
    if s == "faved" {
        return Some(Scope::Faved);
    }
    if s == "queue" {
        return Some(Scope::Queue { paths: Vec::new() });
    }
    if let Some(p) = s.strip_prefix("tree:") {
        return std::path::Path::new(p).is_dir().then(|| Scope::Tree(p.to_string()));
    }
    if let Some(p) = s.strip_prefix("folder:") {
        return std::path::Path::new(p).is_dir().then(|| Scope::Folder(p.to_string()));
    }
    if let Some(id) = s.strip_prefix("console:") {
        return Some(Scope::Console(id.to_string()));
    }
    if let Some(name) = s.strip_prefix("game:") {
        return Some(Scope::Game(name.to_string()));
    }
    if let Some(name) = s.strip_prefix("artist:") {
        return Some(Scope::Artist(name.to_string()));
    }
    if let Some(name) = s.strip_prefix("album:") {
        return Some(Scope::Album(name.to_string()));
    }
    if let Some(id) = s.strip_prefix("playlist:") {
        let tracks = db.get_playlist_tracks(id).ok()?;
        return Some(Scope::Playlist { ids: tracks.iter().map(|t| t.id.clone()).collect(), id: id.to_string() });
    }
    None
}

struct TableState {
    all: Vec<tunante_core::db::models::Track>,
    tracks: Vec<tunante_core::db::models::Track>,
    sort_key: String,
    asc: bool,
    filter: String,
    /// Which catalog columns are visible, in DISPLAY order — the user can
    /// drag headers around, so the vector's order is the table's order.
    visible: Vec<String>,
    /// Per-key width weights (same unit as ColumnDef.fraction), only for
    /// columns the user has resized by hand; everything else keeps its
    /// default. Persisted as `key:weight` in mini.table_columns.
    widths: std::collections::HashMap<String, f32>,
    /// What the table is narrowed to (library / faved / folder / console /
    /// playlist). The old desktop's context-aware TrackList, one field.
    scope: Scope,
    built: bool,
    /// Indices into `tracks`. Cleared on every rebuild: a sort or a filter
    /// reshuffles what the indices mean, and a stale selection pointing at
    /// different songs is worse than an empty one.
    selected: std::collections::HashSet<usize>,
    /// Where a Shift-range grows from.
    anchor: usize,
    /// «Álbum / Juego» shows which of the two first — the old desktop's
    /// `album_game_prefers` setting; the other is the fallback.
    album_game_prefers_game: bool,
    /// How the ★ column paints a rating: 0 = the full five, 1 = a single
    /// filled star when rating > 0 (a binary toggle), like the old desktop.
    star_mode: i32,
    /// Bumped by every rebuild, so the queue-badge pass in the timer knows
    /// the rows are fresh (and badge-less) even when the queue is not.
    stamp: u64,
}

impl Default for TableState {
    /// By title, ascending — matching the `table-sort-col: 1` the UI declares,
    /// so the arrow in the header tells the truth before the first click.
    fn default() -> Self {
        Self {
            all: Vec::new(),
            tracks: Vec::new(),
            sort_key: "title".to_string(),
            asc: true,
            filter: String::new(),
            visible: DEFAULT_COLUMNS.split(',').map(str::to_string).collect(),
            widths: std::collections::HashMap::new(),
            scope: Scope::Library,
            built: false,
            selected: std::collections::HashSet::new(),
            anchor: 0,
            album_game_prefers_game: false,
            star_mode: 0,
            stamp: 0,
        }
    }
}

/// What one search worker sends back for one candidate.
struct CoverHit {
    bytes: Option<Vec<u8>>,
    source: String,
    name: String,
    conf: String,
    url: String,
}

enum CoverMsg {
    Status(String),
    /// (done, total) of the bulk run, for the sheet's bar.
    BulkProgress(usize, usize),
    /// Generation-stamped: a search's async results must never overwrite a
    /// fresher search's — the picker showed one game's covers under another
    /// game's title otherwise.
    Options { generation: u64, hits: Vec<CoverHit> },
    Saved,
    BulkStatus(String),
    /// game, console label, source, action — the dry run's findings.
    BulkPlans(Vec<(String, String, String, String, bool)>),
    BulkDone { written: usize, stamp: u64 },
    NamesReady {
        titles: Vec<String>,
        lengths: Vec<String>,
        named: usize,
    },
    NamesProblem(String),
    NamesApplied(usize),
    /// Generation-stamped: typing outruns the network, and a stale answer
    /// must never overwrite a fresher one.
    ReclassSuggestions { generation: u64, names: Vec<String> },
}

/// The desktop's suggest_game_names, on a worker: what the library already
/// calls things, the Libretro index for the machine (No-Intro names — the
/// exact strings the cover downloader will later match), and Steam for what
/// no console archive carries.
fn spawn_reclass_suggest(
    tx: std::sync::mpsc::Sender<CoverMsg>,
    generation: u64,
    console_id: String,
    query: String,
    library: Vec<String>,
) {
    std::thread::spawn(move || {
        let q = query.trim().to_lowercase();
        let mut out: Vec<String> = Vec::new();
        let mut seen: std::collections::HashSet<String> = Default::default();
        let mut push = |name: String, out: &mut Vec<String>| {
            if seen.insert(name.to_lowercase()) {
                out.push(name);
            }
        };

        for g in library {
            if g.to_lowercase().contains(&q) {
                push(g, &mut out);
            }
        }

        let http = tunante_art::http::UreqHttp::default();
        if let Some(system) = tunante_core::console::by_id(&console_id).and_then(|c| c.libretro) {
            if let Ok(index) = tunante_art::archive::index_for(&http, system) {
                for e in &index.entries {
                    // The stem before the first region group, which is the game.
                    let base = e.file.split(" (").next().unwrap_or(&e.file).trim();
                    if base.to_lowercase().contains(&q) {
                        push(base.to_string(), &mut out);
                    }
                    if out.len() > 40 {
                        break;
                    }
                }
            }
        }
        if out.len() < 8 {
            for name in tunante_art::sources::suggest_names(&http, &query) {
                push(name, &mut out);
                if out.len() >= 12 {
                    break;
                }
            }
        }
        out.sort_by_key(|n| {
            let l = n.to_lowercase();
            (if l.starts_with(&q) { 0 } else { 1 }, n.len(), l)
        });
        out.truncate(12);
        let _ = tx.send(CoverMsg::ReclassSuggestions { generation, names: out });
    });
}

/// Ask the archive for the track names of a one-file-per-game rip, off the UI
/// thread. Fetches and counts, refuses on any mismatch — position is the
/// entire mapping, and a listing of the wrong length would rename every track
/// to the wrong song.
fn spawn_names_fetch(
    tx: std::sync::mpsc::Sender<CoverMsg>,
    system: &'static str,
    game: String,
    subsongs: usize,
) {
    std::thread::spawn(move || {
        use tunante_art::tracklist;
        let http = tunante_art::http::UreqHttp::default();
        let entries = tracklist::fetch(&http, system, &game);
        if entries.is_empty() {
            let _ = tx.send(CoverMsg::NamesProblem(
                tunante_core::i18n::tr("No hay listado para «{}» en el archivo.").replace("{}", &game),
            ));
            return;
        }
        if !tracklist::matches_subsongs(&entries, subsongs) {
            let _ = tx.send(CoverMsg::NamesProblem(
                tunante_core::i18n::tr(
                    "El archivo lista {} pistas y este fichero tiene {}. \
                     La posición es todo el mapeo: otra cuenta es otro rip, y \
                     aplicarlo renombraría cada pista mal.",
                )
                .replacen("{}", &entries.len().to_string(), 1)
                .replacen("{}", &subsongs.to_string(), 1),
            ));
            return;
        }
        let named = tracklist::named_count(&entries);
        if named == 0 {
            let _ = tx.send(CoverMsg::NamesProblem(
                tunante_core::i18n::tr(
                    "El archivo lista {} pistas de «{}» pero no ha nombrado \
                     ninguna — todo son «Track N». No hay nada que renombrar.",
                )
                .replacen("{}", &entries.len().to_string(), 1)
                .replacen("{}", &game, 1),
            ));
            return;
        }
        let _ = tx.send(CoverMsg::NamesReady {
            titles: entries
                .iter()
                .map(|e| {
                    if tracklist::is_placeholder(e) {
                        String::new()
                    } else {
                        e.title.clone()
                    }
                })
                .collect(),
            lengths: entries.iter().map(|e| e.length.clone()).collect(),
            named,
        });
    });
}

/// Write the names as an `.m3u` beside the file and re-seal the library rows
/// through the ordinary path: a fresh probe, which already prefers an m3u
/// title over everything else. Never overwrites a playlist Tunante did not
/// write — one already there was put there by somebody.
fn spawn_names_apply(
    tx: std::sync::mpsc::Sender<CoverMsg>,
    dbfile: PathBuf,
    file: String,
    titles: Vec<String>,
    lengths: Vec<String>,
) {
    std::thread::spawn(move || {
        use tunante_art::tracklist;
        let path = std::path::PathBuf::from(&file);
        let Some(name) = path.file_name().map(|n| n.to_string_lossy().to_string()) else {
            let _ = tx.send(CoverMsg::NamesProblem(tunante_core::i18n::tr("no es un fichero").into()));
            return;
        };
        let m3u = path.with_extension("m3u");
        if m3u.exists() {
            let ours = std::fs::read_to_string(&m3u)
                .map(|b| tracklist::is_ours(&b))
                .unwrap_or(false);
            if !ours {
                let _ = tx.send(CoverMsg::NamesProblem(
                    tunante_core::i18n::tr(
                        "{} ya existe junto al fichero y no lo escribió Tunante. \
                         Reemplazarlo tiraría el trabajo de alguien.",
                    )
                    .replace(
                        "{}",
                        &m3u.file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default(),
                    ),
                ));
                return;
            }
        }
        let entries: Vec<tracklist::Entry> = titles
            .iter()
            .enumerate()
            .map(|(i, t)| tracklist::Entry {
                number: i as u32 + 1,
                title: t.clone(),
                length: lengths.get(i).cloned().unwrap_or_default(),
            })
            .collect();
        if let Err(e) = std::fs::write(&m3u, tracklist::to_m3u(&name, &entries)) {
            let _ = tx.send(CoverMsg::NamesProblem(format!(
                "{}: {e}",
                tunante_core::i18n::tr("no se pudo escribir {}").replace("{}", &m3u.display().to_string()),
            )));
            return;
        }

        // Re-read through the pipe and swap the rows — the watcher's own
        // recipe, on the watcher's own kind of private connection.
        let Ok(values) = tunante_helper::probe(
            &path,
            tunante_helper::scan::PROBE_TIMEOUT,
            true,
        ) else {
            let _ = tx.send(CoverMsg::NamesProblem(
                tunante_core::i18n::tr("el m3u se escribió, pero la relectura falló").into(),
            ));
            return;
        };
        let Ok(db) = Database::new(&dbfile) else {
            let _ = tx.send(CoverMsg::NamesProblem(tunante_core::i18n::tr("sin base de datos").into()));
            return;
        };
        let _ = db.remove_tracks_by_base_path(&file);
        let mut n = 0usize;
        for v in values {
            if let Ok(track) = serde_json::from_value::<tunante_core::db::models::Track>(v) {
                if db.insert_track(&track).is_ok() {
                    n += 1;
                }
            }
        }
        let _ = tx.send(CoverMsg::NamesApplied(n));
    });
}

/// The whole-library cover run, both halves: `dry` previews, `!dry` writes
/// behind a manifest so exactly this run can be undone. One request per game
/// — a hundred tracks of one soundtrack want one cover between them —
/// deduplicated on the matcher's notion of sameness.
fn spawn_bulk_covers(
    tx: std::sync::mpsc::Sender<CoverMsg>,
    tracks: Vec<tunante_core::db::models::Track>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    dry: bool,
) {
    std::thread::spawn(move || {
        let mut seen = std::collections::HashSet::new();
        let reqs: Vec<tunante_art::resolver::CoverRequest> = tracks
            .iter()
            .filter(|t| {
                seen.insert((
                    t.console_id.clone(),
                    tunante_art::name::normalize(&t.game).key,
                ))
            })
            .map(|t| cover_request_for(t, !dry))
            .collect();

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let manifest = (!dry)
            .then(|| {
                tunante_art::folder::Manifest::new(&tunante_art::cache::cache_dir(), stamp).ok()
            })
            .flatten();

        let opts = tunante_art::resolver::BulkOptions {
            dry_run: dry,
            min_confidence: tunante_art::Confidence::High,
            cancel,
            ..Default::default()
        };
        let verb = tunante_core::i18n::tr(if dry { "Buscando" } else { "Descargando" });
        let started = std::time::Instant::now();
        let plans = cover_resolver().resolve_many(reqs, &opts, |p| {
            // The old panel's humanized ETA, from the pace so far.
            let eta = if p.done > 0 && p.done < p.total {
                let secs = started.elapsed().as_secs_f64() / p.done as f64
                    * (p.total - p.done) as f64;
                if secs < 60.0 {
                    format!(" · {}", tunante_core::i18n::tr("menos de un minuto"))
                } else if secs < 3600.0 {
                    format!(" · ~{} min", (secs / 60.0).round() as u64)
                } else {
                    format!(" · ~{}h {}m", secs as u64 / 3600, (secs as u64 % 3600) / 60)
                }
            } else {
                String::new()
            };
            let current = if p.current.is_empty() {
                String::new()
            } else {
                format!("\n{}", p.current)
            };
            let _ = tx.send(CoverMsg::BulkProgress(p.done, p.total));
            let _ = tx.send(CoverMsg::BulkStatus(format!(
                "{verb}… {}{eta}{current}",
                tunante_core::i18n::tr("{}/{} · {} encontradas")
                    .replacen("{}", &p.done.to_string(), 1)
                    .replacen("{}", &p.total.to_string(), 1)
                    .replacen("{}", &p.found.to_string(), 1),
            )));
        });

        if dry {
            let rows = plans
                .iter()
                .map(|p| {
                    let will_write =
                        p.existing.is_none() && p.source != "none" && p.url.is_some();
                    let action = if p.existing.is_some() {
                        "ya tiene (se conserva)"
                    } else if !will_write {
                        "sin resultado"
                    } else {
                        "se escribiría"
                    };
                    (
                        p.game.clone(),
                        tunante_core::console::by_id(&p.console_id)
                            .map(|c| tunante_core::i18n::tr(c.name_es))
                            .unwrap_or_default(),
                        if p.source == "none" { String::new() } else { p.source.clone() },
                        tunante_core::i18n::tr(action),
                        will_write,
                    )
                })
                .collect();
            let _ = tx.send(CoverMsg::BulkPlans(rows));
        } else {
            let mut written = 0usize;
            for p in plans.iter().filter_map(|p| p.written.as_ref()) {
                if let Some(m) = &manifest {
                    let _ = m.record(std::path::Path::new(p));
                }
                written += 1;
            }
            let _ = tx.send(CoverMsg::BulkDone { written, stamp });
        }
    });
}

/// One resolver for the whole app: it owns the HTTP agent with its per-host
/// gates and the archive caches, and all of that is worth sharing.
fn cover_resolver() -> std::sync::Arc<tunante_art::resolver::Resolver> {
    static R: std::sync::OnceLock<std::sync::Arc<tunante_art::resolver::Resolver>> =
        std::sync::OnceLock::new();
    std::sync::Arc::clone(
        R.get_or_init(|| std::sync::Arc::new(tunante_art::resolver::Resolver::new())),
    )
}

/// Turn a track into a lookup — the mirror of the desktop's `request_for`,
/// candidate order included: the resolved game first, because for a rip that
/// is the album tag even when the folder is called `ct/`.
fn cover_request_for(
    track: &tunante_core::db::models::Track,
    store_in_folder: bool,
) -> tunante_art::resolver::CoverRequest {
    let candidates =
        tunante_art::resolver::candidates_for(&track.game, &track.album, &track.path);
    let (real, _) = tunante_core::vgm_path::parse_vgm_path(&track.path);
    let dir = store_in_folder
        .then(|| std::path::Path::new(real).parent().map(|p| p.to_path_buf()))
        .flatten();
    let all: Vec<(String, String)> = tunante_core::console::CONSOLES
        .iter()
        .filter_map(|c| c.libretro.map(|s| (c.id.to_string(), s.to_string())))
        .collect();
    tunante_art::resolver::CoverRequest {
        libretro_system: tunante_core::console::by_id(&track.console_id)
            .and_then(|c| c.libretro)
            .map(str::to_string),
        other_systems: all
            .into_iter()
            .filter(|(o, _)| *o != track.console_id)
            .collect(),
        console_id: track.console_id.clone(),
        candidates,
        dir,
    }
}

/// Ask every archive and service, then fetch the thumbnails, all off the UI
/// thread. Twelve candidates: enough to pick from, few enough that the
/// downloads finish while the person is still reading the names.
fn spawn_cover_search(
    tx: std::sync::mpsc::Sender<CoverMsg>,
    track: tunante_core::db::models::Track,
    query: Option<String>,
    generation: u64,
) {
    std::thread::spawn(move || {
        use tunante_art::http::Http;
        let req = cover_request_for(&track, false);
        let hits = cover_resolver().options(&req, query.as_deref(), 12);
        let http = tunante_art::http::UreqHttp::default();
        let out = hits
            .into_iter()
            .map(|h| CoverHit {
                bytes: http
                    .get(&h.url, 4 * 1024 * 1024)
                    .ok()
                    .filter(|r| r.is_success())
                    .map(|r| r.body),
                source: h.source.to_string(),
                name: h.matched_name,
                conf: tunante_core::i18n::tr(match h.confidence {
                    tunante_art::Confidence::Exact => "exacta",
                    tunante_art::Confidence::High => "alta",
                    tunante_art::Confidence::Medium => "media",
                    _ => "baja",
                }),
                url: h.url,
            })
            .collect();
        let _ = tx.send(CoverMsg::Options { generation, hits: out });
    });
}

/// The scan knobs, read where every probing path can share them. Mini's
/// tradition is the fast scan (a phone cannot afford silence detection), so
/// `fast_scan` defaults ON here — the desktop defaulted off. "false" in the
/// shared key means someone asked for the thorough one.
fn probe_opts(db: &Database) -> tunante_helper::ProbeOpts {
    let get = |k: &str| db.get_setting(k).ok().flatten();
    tunante_helper::ProbeOpts {
        fast: get("fast_scan").map(|v| v != "false").unwrap_or(true),
        loop_max_ms: get("loop_max_seconds")
            .and_then(|v| v.parse::<i64>().ok())
            .filter(|s| *s > 0)
            .map(|s| s * 1000),
        vgm_loop_count: get("vgm_loop_count").and_then(|v| v.parse::<f64>().ok()),
        caps_all: get("loop_max_caps_all").map(|v| v == "true").unwrap_or(false),
    }
}

/// With continue-from-queue on, a user-queued track from elsewhere asks for
/// its own context once it plays. Called after every advance that can pop
/// the user queue.
fn adopt_pending_context(p: &mut player::Player, db: &Database) {
    if let Some(t) = p.take_pending_context() {
        let folder = std::path::Path::new(
            tunante_core::vgm_path::parse_vgm_path(&t.path).0,
        )
        .parent()
        .map(|d| d.to_string_lossy().to_string())
        .unwrap_or_default();
        let tracks = library::folder_context(db, &folder);
        if tracks.is_empty() {
            // Its folder has no rows any more: drop the request, or the timer
            // that adopts it would ask again every tick.
            p.clear_pending_context();
        } else {
            p.adopt_context(tracks, &t.id);
        }
    }
}

/// The column catalog: everything the table can show. `fraction` values are
/// relative weights, normalised when the visible subset is built.
struct ColumnDef {
    key: &'static str,
    label: &'static str,
    fraction: f32,
    right: bool,
}

const TABLE_COLUMNS: &[ColumnDef] = &[
    ColumnDef { key: "playing", label: "▶", fraction: 0.4, right: false },
    ColumnDef { key: "n", label: "#", fraction: 0.5, right: false },
    ColumnDef { key: "title", label: "Título", fraction: 3.4, right: false },
    ColumnDef { key: "artist", label: "Artista", fraction: 2.2, right: false },
    ColumnDef { key: "album", label: "Álbum", fraction: 2.4, right: false },
    ColumnDef { key: "game", label: "Juego", fraction: 2.4, right: false },
    ColumnDef { key: "console", label: "Consola", fraction: 1.3, right: false },
    ColumnDef { key: "albumgame", label: "Álbum / Juego", fraction: 2.4, right: false },
    ColumnDef { key: "albumartist", label: "Artista del álbum", fraction: 2.0, right: false },
    ColumnDef { key: "disc", label: "Disco", fraction: 0.6, right: true },
    ColumnDef { key: "stars", label: "★", fraction: 1.4, right: false },
    ColumnDef { key: "duration", label: "Duración", fraction: 1.0, right: true },
    ColumnDef { key: "codec", label: "Códec", fraction: 1.0, right: false },
    ColumnDef { key: "bitrate", label: "Bitrate", fraction: 1.0, right: true },
    ColumnDef { key: "samplerate", label: "Muestreo", fraction: 1.1, right: true },
    ColumnDef { key: "channels", label: "Canales", fraction: 0.9, right: true },
    ColumnDef { key: "size", label: "Tamaño", fraction: 1.0, right: true },
    ColumnDef { key: "path", label: "Ruta", fraction: 3.4, right: false },
    ColumnDef { key: "net", label: "Red", fraction: 1.1, right: false },
];

const DEFAULT_COLUMNS: &str = "playing,n,title,artist,game,console,stars,duration";

/// One cell, painted. The UI never computes a cell — the GridLine rule.
fn cell_for(t: &tunante_core::db::models::Track, key: &str, prefers_game: bool, star_mode: i32) -> String {
    match key {
        "albumgame" => {
            let (first, second) = if prefers_game {
                (&t.game, &t.album)
            } else {
                (&t.album, &t.game)
            };
            if first.is_empty() { second.clone() } else { first.clone() }
        }
        "n" => t.track_number.map(|n| n.to_string()).unwrap_or_default(),
        "title" => {
            if t.title.is_empty() { t.path.clone() } else { t.title.clone() }
        }
        "artist" => t.artist.clone(),
        "album" => t.album.clone(),
        "game" => t.game.clone(),
        "console" => table_console_label(t).to_string(),
        "albumartist" => t.album_artist.clone(),
        "disc" => t.disc_number.map(|n| n.to_string()).unwrap_or_default(),
        "samplerate" => t
            .sample_rate
            .map(|r| format!("{r} Hz"))
            .unwrap_or_default(),
        "channels" => match t.channels {
            Some(1) => tunante_core::i18n::tr("mono"),
            Some(2) => tunante_core::i18n::tr("estéreo"),
            Some(n) => n.to_string(),
            None => String::new(),
        },
        // Painted by the UI from the now-playing path, not from the track.
        "playing" => String::new(),
        "stars" => stars_for_mode(t.rating, star_mode),
        "duration" => format!("{}:{:02}", t.duration_ms / 60_000, (t.duration_ms / 1_000) % 60),
        "codec" => t.codec.clone(),
        "bitrate" => t
            .bitrate
            .map(|b| format!("{b} kbps"))
            .unwrap_or_default(),
        "size" => {
            if t.file_size <= 0 {
                String::new()
            } else if t.file_size < 1024 * 1024 {
                format!("{} KB", t.file_size / 1024)
            } else {
                format!("{:.1} MB", t.file_size as f64 / (1024.0 * 1024.0))
            }
        }
        "path" => t.path.clone(),
        _ => String::new(),
    }
}

/// Rebuild the column models the UI paints from: the visible subset with
/// fractions normalised to sum 1, and the chooser with its ticks.
/// The `mini.table_columns` value: keys in display order, each carrying its
/// hand-set weight when there is one.
fn persist_columns(st: &TableState) -> String {
    st.visible
        .iter()
        .map(|k| match st.widths.get(k) {
            Some(w) => format!("{k}:{w:.4}"),
            None => k.clone(),
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn rebuild_columns(
    ui: &AppWindow,
    st: &TableState,
    columns_model: &VecModel<TableColumn>,
    choices_model: &VecModel<ColumnChoice>,
) {
    // The visible vector's order is the display order — headers are
    // draggable — and a hand-resized column keeps its weight.
    let defs: Vec<&ColumnDef> = st
        .visible
        .iter()
        .filter_map(|k| TABLE_COLUMNS.iter().find(|d| d.key == *k))
        .collect();
    let weight = |d: &ColumnDef| st.widths.get(d.key).copied().unwrap_or(d.fraction);
    let total: f32 = defs.iter().map(|d| weight(d)).sum();
    columns_model.set_vec(
        defs.iter()
            .map(|d| TableColumn {
                key: SharedString::from(d.key),
                label: SharedString::from(tunante_core::i18n::tr(d.label)),
                fraction: weight(d) / total.max(0.001),
                right: d.right,
            })
            .collect::<Vec<_>>(),
    );
    choices_model.set_vec(
        TABLE_COLUMNS
            .iter()
            .map(|d| ColumnChoice {
                key: SharedString::from(d.key),
                // The header wears a glyph; the chooser needs a word.
                label: SharedString::from(tunante_core::i18n::tr(if d.key == "playing" {
                    "Reproduciendo"
                } else {
                    d.label
                })),
                shown: st.visible.iter().any(|k| k == d.key),
            })
            .collect::<Vec<_>>(),
    );
    let _ = ui;
}

/// Push the selection set back into the rows. A full pass with one set_vec:
/// selection changes happen at click speed, and the spike put a whole-model
/// swap at 11–21 ms over 30k rows — simpler than bookkeeping point updates.
fn repaint_selection(st: &TableState, model: &VecModel<TableRow>) {
    // Per-row updates, never set_vec: replacing the whole model makes the
    // ListView rebuild every row element, and the TouchArea that counted
    // the first click of a double-click dies with it — which is why
    // double-clicking a track played nothing for the first human to try.
    // set_row_data only notifies the row, and only changed rows at that.
    for i in 0..model.row_count() {
        if let Some(mut r) = model.row_data(i) {
            let should = st.selected.contains(&i);
            if r.selected != should {
                r.selected = should;
                model.set_row_data(i, r);
            }
        }
    }
}

/// Five glyphs, filled up to the rating. Pre-painted here because the UI
/// never needs the number back — a click reports which star was hit.
fn stars_for(rating: i32) -> String {
    let r = rating.clamp(0, 5) as usize;
    "★".repeat(r) + &"☆".repeat(5 - r)
}

/// The rating as the chosen display mode paints it: mode 0 is the full five,
/// mode 1 is a single star — filled when rated at all, hollow when not.
fn stars_for_mode(rating: i32, mode: i32) -> String {
    if mode == 1 {
        (if rating > 0 { "★" } else { "☆" }).to_string()
    } else {
        stars_for(rating)
    }
}

fn table_console_label(t: &tunante_core::db::models::Track) -> String {
    tunante_core::i18n::tr(tunante_core::console::label_es(tunante_core::console::key_of(t)))
}

/// What the row menu can filter a track by: the words for the entry, and the
/// scope it opens.
///
/// The value comes from the same function the scope filters with, never from
/// the cell the table painted. They disagree often enough to matter: the
/// Artista column shows `artist`, while the artist scope groups by
/// `album_artist` when there is one, so a compilation's row would have offered
/// a name that matches nothing and opened an empty table. The Consola cell is
/// a translated label and the scope wants the key behind it.
fn row_scope(t: &tunante_core::db::models::Track, kind: &str) -> Option<(String, Scope)> {
    match kind {
        "game" => {
            let name = tunante_core::games::game_of(t);
            (!name.is_empty()).then(|| (name.clone(), Scope::Game(name)))
        }
        "artist" => {
            let name = tunante_core::artists::artist_of(t).to_string();
            (!name.is_empty()).then(|| (name.clone(), Scope::Artist(name)))
        }
        "console" => {
            // An unclassified track has no console, and "Ver la consola: Otros"
            // on an ordinary album is noise rather than an offer.
            let key = tunante_core::console::key_of(t);
            (key != tunante_core::console::UNKNOWN)
                .then(|| (table_console_label(t), Scope::Console(key.to_string())))
        }
        "album" => {
            let name = t.album.trim().to_string();
            (!name.is_empty()).then(|| (name.clone(), Scope::Album(name)))
        }
        _ => None,
    }
}

/// The row menu's wording for one of those entries. Empty when the row has
/// nothing of that kind, which is what hides the entry.
fn row_scope_label(t: &tunante_core::db::models::Track, kind: &str) -> String {
    let Some((name, _)) = row_scope(t, kind) else {
        return String::new();
    };
    // Spelled out per kind on purpose: a game and its album share a name often
    // enough that "Ver todo de X" twice in one menu would be a coin toss.
    //
    // Each literal sits inside its own tr() rather than being picked by the
    // match and translated after: scripts/check-i18n.py reads the source, and a
    // string it only ever sees assigned to a variable is one it reports as
    // never reaching the catalog.
    let pattern = match kind {
        "game" => tunante_core::i18n::tr("Ver el juego: {}"),
        "artist" => tunante_core::i18n::tr("Ver el artista: {}"),
        "console" => tunante_core::i18n::tr("Ver la consola: {}"),
        "album" => tunante_core::i18n::tr("Ver el álbum: {}"),
        _ => return String::new(),
    };
    pattern.replace("{}", &name)
}

/// Point the table at a scope and bring it up — the desktop's "open this,
/// filtered".
///
/// Lifted out of the Juegos grid's tap handler so the row menu opens a game
/// exactly the way a card in that grid does: same sort reset, same chip, same
/// sidebar highlight. Two callers, one behaviour.
fn open_scope_in_table(
    ui: &AppWindow,
    db: &Database,
    state: &RefCell<TableState>,
    model: &VecModel<TableRow>,
    scope: Scope,
) {
    let mut st = state.borrow_mut();
    if !st.built {
        st.built = true;
        st.all = db.get_all_tracks().unwrap_or_default();
    }
    if st.sort_key == "__scope__" {
        st.sort_key = "title".to_string();
    }
    let (kind, _) = scope.tag();
    st.scope = scope;
    rebuild_table(&mut st, model);
    ui.set_table_faved(false);
    ui.set_table_scope_kind(SharedString::from(kind));
    ui.set_table_folder_id(SharedString::from(""));
    ui.set_table_scope_label(SharedString::from(scope_label(db, &st.scope)));
    ui.set_table_sort_col(
        st.visible.iter().position(|k| k == &st.sort_key).map(|i| i as i32).unwrap_or(-1),
    );
    drop(st);
    ui.set_show_table_tick(ui.get_show_table_tick() + 1);
}

/// The sidebar's pinned folders, re-read whole: the list is short and the
/// database is the one truth about it.
fn refresh_pinned(db: &Database, model: &VecModel<PinnedRow>) {
    let row = |id: String, path: &str, removable: bool| {
        let (kind, state, state_text) = netview::pinned_state(path);
        PinnedRow {
        kind,
        state,
        state_text: SharedString::from(state_text),
        name: SharedString::from(netui::folder_name(db, path).unwrap_or_else(|| {
            std::path::Path::new(path)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| path.to_string())
        })),
        count: SharedString::from(
            db.count_tracks_under(path)
                .map(|n| n.to_string())
                .unwrap_or_default(),
        ),
        id: SharedString::from(id),
        removable,
        }
    };
    // The library's roots first (they leave through Ajustes, never from
    // here), then the pinned folders with their hover ✕ — the old
    // sidebar's Folders section, both kinds in one list.
    let mut rows: Vec<PinnedRow> = db
        .get_monitored_folders()
        .unwrap_or_default()
        .into_iter()
        .map(|f| row(format!("root:{}", f.id), &f.path, false))
        .collect();
    rows.extend(
        db.get_pinned_folders()
            .unwrap_or_default()
            .into_iter()
            .map(|f| row(f.id.clone(), &f.path, true)),
    );
    model.set_vec(rows);
}

/// The chip text for the table's current scope, or "" for library/faved.
fn scope_label(db: &Database, scope: &Scope) -> String {
    match scope {
        Scope::Console(id) => tunante_core::i18n::tr("Consola · {}")
            .replace("{}", &tunante_core::i18n::tr(tunante_core::console::label_es(id))),
        Scope::Game(name) => return tunante_core::i18n::tr("Juego · {}").replace("{}", name),
        Scope::Artist(name) => return tunante_core::i18n::tr("Artista · {}").replace("{}", name),
        Scope::Album(name) => return tunante_core::i18n::tr("Álbum · {}").replace("{}", name),
        Scope::Folder(f) | Scope::Tree(f) => tunante_core::i18n::tr("Carpeta · {}").replace(
            "{}",
            &netui::folder_name(db, f).unwrap_or_else(|| {
                std::path::Path::new(f)
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| f.clone())
            }),
        ),
        Scope::Queue { paths } => {
            return tunante_core::i18n::tr("Cola · {} pistas").replace("{}", &paths.len().to_string());
        }
        Scope::Playlist { id, .. } => {
            let name = db
                .get_playlists()
                .unwrap_or_default()
                .into_iter()
                .find(|p| p.id == *id)
                .map(|p| p.name)
                .unwrap_or_default();
            tunante_core::i18n::tr("Lista · {}").replace("{}", &name)
        }
        _ => String::new(),
    }
}

/// A sidebar folder id back to its path: `root:<id>` rows live in
/// monitored_folders, plain ids in pinned_folders.
fn sidebar_folder_path(db: &Database, id: &str) -> Option<String> {
    match id.strip_prefix("root:") {
        Some(rid) => db
            .get_monitored_folders()
            .ok()?
            .into_iter()
            .find(|f| f.id == rid)
            .map(|f| f.path),
        None => db
            .get_pinned_folders()
            .ok()?
            .into_iter()
            .find(|f| f.id == id)
            .map(|f| f.path),
    }
}

/// The consoles that hold music, for the sidebar section — PlaylistRow
/// reused (id, name, count-as-subtitle).
fn refresh_sidebar_consoles(
    db: &Database,
    tree: &Rc<RefCell<library::Tree>>,
    model: &VecModel<PlaylistRow>,
) {
    model.set_vec(
        tree.borrow()
            .console_counts(db)
            .into_iter()
            .map(|(id, name, n)| PlaylistRow {
                id: SharedString::from(id),
                name: SharedString::from(name),
                subtitle: SharedString::from(n.to_string()),
            })
            .collect::<Vec<_>>(),
    );
}

/// The library's roots as Ajustes shows them: removable, watchable.
/// The loose files for Ajustes: one row per file, a subsong set once.
fn refresh_loose(db: &Database, model: &VecModel<LooseRow>) {
    let mut files: Vec<String> = db
        .loose_track_paths()
        .unwrap_or_default()
        .iter()
        .map(|p| tunante_core::vgm_path::parse_vgm_path(p).0.to_string())
        .collect();
    files.dedup();
    model.set_vec(
        files
            .into_iter()
            .map(|f| {
                let p = std::path::Path::new(&f);
                LooseRow {
                    name: p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default().into(),
                    dir: p.parent().map(|d| d.to_string_lossy().to_string()).unwrap_or_default().into(),
                    path: f.into(),
                }
            })
            .collect::<Vec<_>>(),
    );
}

/// Forget loose tracks: every one, or those of one file (`file#n` included).
fn remove_loose(db: &Database, file: Option<&str>) {
    let paths: Vec<String> = db
        .loose_track_paths()
        .unwrap_or_default()
        .into_iter()
        .filter(|p| file.is_none_or(|f| tunante_core::vgm_path::parse_vgm_path(p).0 == f))
        .collect();
    match db.remove_tracks_by_paths(&paths) {
        Ok(n) => eprintln!("[loose] {n} pistas sueltas fuera"),
        Err(e) => eprintln!("[loose] no se pudieron quitar: {e}"),
    }
}

fn refresh_library_folders(db: &Database, model: &VecModel<FolderRow>) {
    model.set_vec(
        db.get_monitored_folders()
            .unwrap_or_default()
            .into_iter()
            // Network sources have their own list in "Red y caché".
            .filter(|f| !tunante_core::netroot::is_in_mirror_str(&f.path))
            .map(|f| FolderRow {
                id: SharedString::from(f.id),
                path: SharedString::from(f.path),
                watching: f.watching_enabled,
            })
            .collect::<Vec<_>>(),
    );
}

/// The sidebar's numbers: every entry that is a set says how big it is.
fn refresh_counts(db: &Database, ui: &AppWindow) {
    if let Ok((total, faved)) = db.count_tracks() {
        ui.set_total_count(SharedString::from(total.to_string()));
        ui.set_faved_count(SharedString::from(faved.to_string()));
    }
}

/// Apply the filter and the sort, and hand the result to the UI model.
/// The tracks the table's scope holds, before its filter and its sort, in the
/// order both start from.
fn table_base(st: &TableState) -> Vec<tunante_core::db::models::Track> {
    // The scope decides the base set; a playlist keeps its own order, so it
    // is built by id rather than filtered out of `all`.
    match &st.scope {
        Scope::Queue { paths } => {
            let by_path: std::collections::HashMap<&str, &tunante_core::db::models::Track> =
                st.all.iter().map(|t| (t.path.as_str(), t)).collect();
            paths
                .iter()
                .filter_map(|p| by_path.get(p.as_str()).map(|t| (*t).clone()))
                .collect()
        }
        Scope::Playlist { ids, .. } => {
            let by_id: std::collections::HashMap<&str, &tunante_core::db::models::Track> =
                st.all.iter().map(|t| (t.id.as_str(), t)).collect();
            ids.iter()
                .filter_map(|id| by_id.get(id.as_str()).map(|t| (*t).clone()))
                .collect()
        }
        Scope::Artist(name) => tunante_core::artists::tracks_of(&st.all, name)
            .into_iter()
            .cloned()
            .collect(),
        Scope::Game(name) => tunante_core::games::tracks_of(&st.all, name)
            .into_iter()
            .cloned()
            .collect(),
        _ => st
            .all
            .iter()
            .filter(|t| match &st.scope {
                Scope::Faved => t.rating > 0,
                Scope::Folder(f) | Scope::Tree(f) => {
                    // Boundary-aware: /a/b must not catch /a/bc.
                    let (real, _) = tunante_core::vgm_path::parse_vgm_path(&t.path);
                    real.strip_prefix(f.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
                }
                Scope::Console(c) => tunante_core::console::key_of(t) == c.as_str(),
                Scope::Album(a) => t.album.trim() == a.as_str(),
                _ => true,
            })
            .cloned()
            .collect(),
    }
}

/// Put `tracks` in the table's order: its sort column and direction, or the
/// stored order where a playlist or the queue keeps it.
///
/// Sorts are stable, so equal keys keep the order they came in — which is why
/// the queue, re-sorted to follow the table, is first put in `table_base`'s
/// order: from any other start, ties would land differently than on screen.
fn sort_table_tracks(st: &TableState, tracks: &mut Vec<tunante_core::db::models::Track>) {
    // A playlist with the sentinel sort keeps its stored order untouched.
    if matches!(st.scope, Scope::Playlist { .. } | Scope::Queue { .. }) && st.sort_key == "__scope__" {
        return;
    }
    match st.sort_key.as_str() {
        "n" => tracks.sort_by_key(|t| t.track_number.unwrap_or(0)),
        "artist" => tracks.sort_by(|a, b| library::plegar(&a.artist).cmp(&library::plegar(&b.artist))),
        "album" => tracks.sort_by(|a, b| library::plegar(&a.album).cmp(&library::plegar(&b.album))),
        "game" => tracks.sort_by(|a, b| library::plegar(&a.game).cmp(&library::plegar(&b.game))),
        "console" => tracks.sort_by(|a, b| table_console_label(a).cmp(&table_console_label(b))),
        "albumgame" => {
            let g = st.album_game_prefers_game;
            tracks.sort_by(|a, b| {
                let pick = |t: &tunante_core::db::models::Track| {
                    let (first, second) = if g { (&t.game, &t.album) } else { (&t.album, &t.game) };
                    library::plegar(if first.is_empty() { second } else { first })
                };
                pick(a).cmp(&pick(b))
            });
        }
        "albumartist" => {
            tracks.sort_by(|a, b| library::plegar(&a.album_artist).cmp(&library::plegar(&b.album_artist)))
        }
        "disc" => tracks.sort_by_key(|t| t.disc_number.unwrap_or(0)),
        "samplerate" => tracks.sort_by_key(|t| t.sample_rate.unwrap_or(0)),
        "channels" => tracks.sort_by_key(|t| t.channels.unwrap_or(0)),
        "stars" => tracks.sort_by_key(|t| t.rating),
        "duration" => tracks.sort_by_key(|t| t.duration_ms),
        "codec" => tracks.sort_by(|a, b| a.codec.cmp(&b.codec)),
        "bitrate" => tracks.sort_by_key(|t| t.bitrate.unwrap_or(0)),
        "size" => tracks.sort_by_key(|t| t.file_size),
        "path" => tracks.sort_by(|a, b| a.path.cmp(&b.path)),
        "net" => tracks.sort_by_cached_key(|t| netview::cell(&t.path).0),
        _ => tracks.sort_by(|a, b| library::plegar(&a.title).cmp(&library::plegar(&b.title))),
    }
    if !st.asc {
        tracks.reverse();
    }
}

/// Keep the queue what the table it was played from shows, as it shows it.
///
/// The list plays top to bottom, and the list is what is on screen: sorting
/// it re-sorts what comes next, a filter narrows it, and clearing the filter
/// widens it again from where playback is. A track the filter hides keeps
/// playing, and after it comes the first row still visible that followed it
/// in the unfiltered list.
fn follow_table(
    st: &TableState,
    played_scope: &RefCell<Scope>,
    player: &RefCell<Option<player::Player>>,
) {
    if *played_scope.borrow() != st.scope {
        return;
    }
    let mut guard = player.borrow_mut();
    let Some(p) = guard.as_mut() else { return };
    let reference = p.queue().current().or(p.current()).cloned();
    let Some((rows, place)) = table_queue(st, p.queue().tracks(), reference.as_ref()) else {
        return;
    };
    let unchanged = p.queue().tracks().iter().map(|t| &t.path).eq(rows.iter().map(|t| &t.path))
        && matches!(&place, library::Place::At(id) if p.queue().current().is_some_and(|c| &c.id == id));
    if unchanged {
        return;
    }
    match place {
        library::Place::At(id) => p.adopt_context(rows, &id),
        library::Place::ResumeAt(k) => p.replace_context_resuming_at(rows, k),
        library::Place::Fresh => p.set_tracks(rows),
    }
}

/// The queue the table's rows make, and where `playing` sits in it. `None`
/// when the current queue is not this table's list at all — a play-next track
/// from elsewhere brought its own folder in — and there is nothing to follow.
fn table_queue(
    st: &TableState,
    queue: &[tunante_core::db::models::Track],
    playing: Option<&tunante_core::db::models::Track>,
) -> Option<(Vec<tunante_core::db::models::Track>, library::Place)> {
    let mut full = table_base(st);
    let in_scope: std::collections::HashSet<&str> = full.iter().map(|t| t.path.as_str()).collect();
    if queue.iter().any(|t| !in_scope.contains(t.path.as_str())) {
        return None;
    }
    let rows = st.tracks.clone();
    let place = match playing {
        Some(t) if rows.iter().any(|r| r.path == t.path) => library::Place::At(t.id.clone()),
        Some(t) if in_scope.contains(t.path.as_str()) => {
            sort_table_tracks(st, &mut full);
            let shown: std::collections::HashSet<&str> = rows.iter().map(|r| r.path.as_str()).collect();
            let after = full
                .iter()
                .skip_while(|r| r.path != t.path)
                .skip(1)
                .find(|r| shown.contains(r.path.as_str()));
            library::Place::ResumeAt(
                after
                    .and_then(|a| rows.iter().position(|r| r.path == a.path))
                    .unwrap_or(rows.len()),
            )
        }
        _ => library::Place::Fresh,
    };
    Some((rows, place))
}

fn rebuild_table(st: &mut TableState, model: &VecModel<TableRow>) {
    st.selected.clear();
    let needle = library::plegar(&st.filter);
    let base = table_base(st);
    let mut tracks: Vec<_> = base
        .into_iter()
        .filter(|t| {
            needle.is_empty()
                || library::plegar(&t.title).contains(&needle)
                || library::plegar(&t.artist).contains(&needle)
                || library::plegar(&t.game).contains(&needle)
        })
        .collect();
    sort_table_tracks(st, &mut tracks);

    model.set_vec(
        tracks
            .iter()
            .map(|t| {
                let (net, net_text, dim) = netview::cell(&t.path);
                TableRow {
                net,
                net_text,
                dim,
                cells: ModelRc::new(VecModel::from(
                    st.visible
                        .iter()
                        .map(|k| SharedString::from(cell_for(t, k, st.album_game_prefers_game, st.star_mode)))
                        .collect::<Vec<_>>(),
                )),
                path: SharedString::from(t.path.as_str()),
                selected: false,
                queue_pos: SharedString::new(),
                tip: SharedString::from({
                    let title = if t.title.is_empty() { t.path.as_str() } else { t.title.as_str() };
                    let mut lines = vec![title.to_string()];
                    let mid: Vec<&str> = [t.artist.as_str(), t.game.as_str(), t.album.as_str()]
                        .into_iter()
                        .filter(|v| !v.is_empty())
                        .collect();
                    if !mid.is_empty() {
                        lines.push(mid.join(" · "));
                    }
                    lines.push(t.path.clone());
                    lines.join("\n")
                }),
                }
            })
            .collect::<Vec<_>>(),
    );
    st.tracks = tracks;
    st.stamp = st.stamp.wrapping_add(1);
}

/// Play a file by path, with its folder as the queue context — or, when the
/// library has never seen it, whatever the decoder says the file contains.
/// The five cover-fit modes, as the desktop stored them. The ints are what
/// the UI switches on; the keys are what the database keeps.
/// Run a shortcut/mouse action by its id, reusing the UI's own callbacks so
/// there is one implementation of each verb. Returns whether it was handled.
fn run_action_by_id(
    ui: &AppWindow,
    player: &Rc<RefCell<Option<player::Player>>>,
    action: &str,
) -> bool {
    match action {
        "play_pause" => ui.invoke_toggle_play(),
        "stop" => ui.invoke_stop_playback(),
        "prev_track" => ui.invoke_prev_track(),
        "next_track" => ui.invoke_next_track(),
        "volume_up" | "volume_down" => {
            if let Some(p) = player.borrow_mut().as_mut() {
                let d = if action == "volume_up" { 0.05 } else { -0.05 };
                p.set_volume((p.volume() + d).clamp(0.0, 1.0));
                ui.set_volume(p.volume());
            }
        }
        "mute" => ui.invoke_toggle_mute(),
        "toggle_shuffle" => ui.invoke_toggle_shuffle(),
        "cycle_repeat" => ui.invoke_cycle_repeat(),
        "focus_search" => ui.set_focus_filter_tick(ui.get_focus_filter_tick() + 1),
        "toggle_fav" => {
            let r = ui.get_now_rating();
            ui.invoke_rate_now(if r > 0 { r } else { 5 });
        }
        _ => return false,
    }
    true
}

/// What a drop on the window does, from whichever thread reports it: the
/// overlay follows the drag, and dropped files join the library as loose
/// tracks (see `tunante_helper::scan::add_files`), probed on a worker.
///
/// The paths that went in land in `added`, which the UI timer drains after the
/// library re-read and shows them in the table (see `reveal_dropped`).
fn drop_handler(
    ui: &AppWindow,
    dbfile: PathBuf,
    dirty: std::sync::Arc<std::sync::atomic::AtomicBool>,
    added: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) -> impl Fn(dnd::Msg) + Clone + Send + Sync + 'static {
    let weak = ui.as_weak();
    move |msg| {
        let (weak, dbfile, dirty, added) = (weak.clone(), dbfile.clone(), dirty.clone(), added.clone());
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            let files = match msg {
                dnd::Msg::Hover(on) => return ui.set_drop_hover(on),
                dnd::Msg::Files(files) => files,
            };
            ui.set_drop_hover(false);
            if files.is_empty() {
                return;
            }
            ui.set_drop_busy(ui.get_drop_busy() + 1);
            std::thread::spawn(move || {
                let paths = Database::new(&dbfile)
                    .map_err(|e| e.to_string())
                    .and_then(|db| tunante_helper::scan::add_files(&db, &files, &probe_opts(&db), |_| {}))
                    .unwrap_or_else(|e| {
                        eprintln!("[drop] {e}");
                        Vec::new()
                    });
                eprintln!("[drop] {} ficheros soltados, {} pistas", files.len(), paths.len());
                let any = !paths.is_empty();
                // Dirty first: the reveal must find the rows already re-read.
                dirty.store(true, std::sync::atomic::Ordering::Relaxed);
                if let Ok(mut a) = added.lock() {
                    a.extend(paths);
                }
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    ui.set_drop_busy((ui.get_drop_busy() - 1).max(0));
                    if !any {
                        ui.set_error_toast(SharedString::from(tunante_core::i18n::tr(
                            "Nada de lo soltado se pudo añadir: no es audio que Tunante sepa leer",
                        )));
                        ui.set_error_toast_age(0);
                    }
                });
            });
        });
    }
}

/// Show what a drop added: Tracks, no search and no scope, the new rows
/// selected and the first one centred — the answer to "did it take them?".
fn reveal_dropped(
    ui: &AppWindow,
    db: &Database,
    state: &RefCell<TableState>,
    model: &VecModel<TableRow>,
    paths: &[String],
) {
    state.borrow_mut().filter.clear();
    ui.set_table_filter(SharedString::new());
    open_scope_in_table(ui, db, state, model, Scope::Library);
    let mut st = state.borrow_mut();
    let wanted: std::collections::HashSet<&str> = paths.iter().map(String::as_str).collect();
    let hits: Vec<usize> = st
        .tracks
        .iter()
        .enumerate()
        .filter(|(_, t)| wanted.contains(t.path.as_str()))
        .map(|(i, _)| i)
        .collect();
    let Some(&first) = hits.first() else { return };
    st.selected = hits.into_iter().collect();
    st.anchor = first;
    repaint_selection(&st, model);
    ui.set_table_cursor(-1);
    ui.set_table_cursor(first as i32);
    ui.set_table_center_row(first as i32);
    ui.set_table_center_tick(ui.get_table_center_tick() + 1);
}

/// A playback failure the user can see, not just stderr: the toast in the
/// corner, dismissed by click or aged out by the timer.
fn show_play_error(ui: &AppWindow, e: &str) {
    eprintln!("no se pudo reproducir: {e}");
    ui.set_error_toast(SharedString::from(format!(
        "{}: {e}",
        tunante_core::i18n::tr("No se pudo reproducir")
    )));
    ui.set_error_toast_age(0);
}

/// The in-app shortcut catalog: id, settings key suffix, row label.
const SHORTCUT_ACTIONS: &[(&str, &str)] = &[
    ("play_pause", "Tecla · Reproducir/Pausa"),
    ("stop", "Tecla · Stop"),
    ("prev_track", "Tecla · Anterior"),
    ("next_track", "Tecla · Siguiente"),
    ("volume_up", "Tecla · Subir volumen"),
    ("volume_down", "Tecla · Bajar volumen"),
    ("mute", "Tecla · Silenciar"),
    ("toggle_shuffle", "Tecla · Aleatorio"),
    ("cycle_repeat", "Tecla · Repetir"),
    ("focus_search", "Tecla · Buscar"),
    ("toggle_fav", "Tecla · Favorito"),
];

/// A stored combo, translated for display only. `shortcut_combo` keeps writing
/// the Spanish canonical name to the database — a binding must not change
/// meaning when the interface language does — so the translation happens here,
/// on the last segment, which is the only one that is a word.
fn tr_shortcut_key(combo: &str) -> String {
    match combo.rsplit_once('+') {
        Some((mods, key)) => format!("{mods}+{}", tunante_core::i18n::tr(key)),
        None => tunante_core::i18n::tr(combo),
    }
}

/// A key event as the display/storage combo ("Ctrl+Alt+P", "Espacio", "F5").
/// None for keys that make no binding (bare modifiers, control chars).
fn shortcut_combo(text: &str, ctrl: bool, alt: bool, shift: bool) -> Option<String> {
    let c = text.chars().next()?;
    // Slint delivers special keys as macOS-style private-use codepoints.
    let name = match c {
        ' ' => "Espacio".to_string(),
        '\u{f700}' => "Arriba".to_string(),
        '\u{f701}' => "Abajo".to_string(),
        '\u{f702}' => "Izquierda".to_string(),
        '\u{f703}' => "Derecha".to_string(),
        '\u{f729}' => "Inicio".to_string(),
        '\u{f72b}' => "Fin".to_string(),
        '\u{f72c}' => "RePág".to_string(),
        '\u{f72d}' => "AvPág".to_string(),
        c @ '\u{f704}'..='\u{f726}' => format!("F{}", c as u32 - 0xf703),
        c if c.is_control() => {
            // Slint names special keys with code points of its own (see
            // i-slint-common/key_codes.rs); they are NOT the ASCII control
            // bytes a terminal sends. This used to fold anything in 1..=26
            // back into a letter, on the belief that Ctrl held turns P into
            // 0x10 — it does not. 0x10 is how Slint spells the *Shift key*,
            // so every Ctrl+Shift built "Ctrl+P" and opened Ajustes on its
            // own; every other modifier had a bogus letter too (Ctrl alone
            // became "Ctrl+Q", Alt "Ctrl+R", AltGr "Ctrl+S"). A letter key
            // never comes through here at all: winit hands it over as
            // `Key::Character`, so Ctrl+P arrives as a plain "p" below.
            match c {
                '\u{8}' => "Retroceso".to_string(),
                '\u{9}' => "Tab".to_string(),
                '\u{a}' => "Intro".to_string(),
                // Backtab is what Shift+Tab arrives as; the shift flag below
                // puts the prefix back on.
                '\u{19}' => "Tab".to_string(),
                // A modifier on its own is not a shortcut.
                _ => return None,
            }
        }
        c => c.to_uppercase().to_string(),
    };
    let mut combo = String::new();
    if ctrl {
        combo.push_str("Ctrl+");
    }
    if alt {
        combo.push_str("Alt+");
    }
    if shift && name.chars().count() > 1 {
        // Shift only matters for named keys; a letter already arrived
        // uppercase and "Shift+A" would just be a second spelling of it.
        combo.push_str("Shift+");
    }
    combo.push_str(&name);
    Some(combo)
}

/// The console dropdown, filtered and ranked: exact name, prefix, a codec
/// the machine owns (`spc` → SNES), then substring — the old type-ahead's
/// order, over a list instead of a field.
fn consoles_for_filter(q: &str) -> Vec<ConsoleOption> {
    let auto = ConsoleOption {
        id: SharedString::from(""),
        name: SharedString::from(tunante_core::i18n::tr("(automática)")),
    };
    let q = q.trim().to_lowercase();
    if q.is_empty() {
        let mut out = vec![auto];
        out.extend(tunante_core::console::CONSOLES.iter().map(|c| ConsoleOption {
            id: SharedString::from(c.id),
            name: SharedString::from(tunante_core::i18n::tr(c.name_es)),
        }));
        return out;
    }
    let mut ranked: Vec<(u8, &tunante_core::console::Console)> = tunante_core::console::CONSOLES
        .iter()
        .filter_map(|c| {
            let name = c.name_es.to_lowercase();
            let name_en = c.name.to_lowercase();
            let codec = c
                .codecs
                .iter()
                .chain(c.weak_codecs.iter())
                .any(|e| *e == q);
            let rank = if name == q || name_en == q {
                0
            } else if name.starts_with(&q) || name_en.starts_with(&q) {
                1
            } else if codec {
                2
            } else if name.contains(&q) || name_en.contains(&q) {
                3
            } else {
                return None;
            };
            Some((rank, c))
        })
        .collect();
    ranked.sort_by_key(|(r, c)| (*r, tunante_core::console::display_order(c.id)));
    let mut out = vec![auto];
    out.extend(ranked.into_iter().map(|(_, c)| ConsoleOption {
        id: SharedString::from(c.id),
        name: SharedString::from(tunante_core::i18n::tr(c.name_es)),
    }));
    out
}

fn vgm_loops_label(v: Option<f64>) -> String {
    match v {
        None => tunante_core::i18n::tr("predeterminado"),
        Some(v) if v <= 1.0 => tunante_core::i18n::tr("1 pasada"),
        Some(v) => tunante_core::i18n::tr("{} pasadas").replace("{}", &(v as i64).to_string()),
    }
}

fn cover_fit_from_key(key: &str) -> i32 {
    match key {
        "contain" => 1,
        "blur" => 2,
        "fill" => 3,
        "none" => 4,
        _ => 0,
    }
}

fn cover_fit_key(fit: i32) -> &'static str {
    match fit {
        1 => "contain",
        2 => "blur",
        3 => "fill",
        4 => "none",
        _ => "cover",
    }
}

fn cover_fit_label(fit: i32) -> String {
    tunante_core::i18n::tr(match fit {
        1 => "entera",
        2 => "con fondo",
        3 => "estirada",
        4 => "original",
        _ => "recortada",
    })
}

/// Ask the desktop for files, with whichever picker it ships. Returns empty
/// on cancel and on desktops with neither tool — the row says so.
fn pick_files() -> Vec<String> {
    let parse = |out: std::process::Output| -> Option<Vec<String>> {
        if !out.status.success() {
            return None;
        }
        Some(
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect(),
        )
    };
    // kdialog first when the session is KDE; zenity otherwise. Both print
    // one path per line with these flags.
    let kde = std::env::var("XDG_CURRENT_DESKTOP")
        .map(|d| d.to_uppercase().contains("KDE"))
        .unwrap_or(false);
    let kdialog = || {
        std::process::Command::new("kdialog")
            .args(["--getopenfilename", ".", "", "--multiple", "--separate-output"])
            .output()
            .ok()
            .and_then(parse)
    };
    let zenity = || {
        std::process::Command::new("zenity")
            .args(["--file-selection", "--multiple", "--separator=\n"])
            .output()
            .ok()
            .and_then(parse)
    };
    let picked = if kde {
        kdialog().or_else(zenity)
    } else {
        zenity().or_else(kdialog)
    };
    picked.unwrap_or_default()
}

fn play_from_path(
    ui: &AppWindow,
    db: &Database,
    player: &Rc<RefCell<Option<player::Player>>>,
    queue_model: &VecModel<QueueRow>,
    path: &str,
) {
    let folder = std::path::Path::new(path)
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();

    let mut tracks = library::folder_context(db, &folder);
    // Not in the library yet — ask the decoder about it directly, so the
    // app can play a file it has never scanned.
    if tracks.is_empty() {
        if let Ok(values) = tunante_helper::probe(
            std::path::Path::new(path),
            std::time::Duration::from_secs(20),
            false,
        ) {
            tracks = values
                .into_iter()
                .filter_map(|v| serde_json::from_value(v).ok())
                .collect();
        }
    }

    let start = tracks.iter().position(|t| t.path == path).unwrap_or(0);
    if let Some(p) = player.borrow_mut().as_mut() {
        p.set_tracks(tracks.clone());
        match p.play_index(start) {
            Ok(()) => push_now_playing(ui, p),
            Err(e) => show_play_error(ui, &e),
        }
        // The context walks in order; the queue shows only what was hand-queued.
        refresh_queue(p, queue_model);
    }
    ui.set_setup_mode(false);
}

/// Move the "now playing" marker to wherever the queue says we are.
///
/// Asks the queue for the index rather than hunting for a matching title: two
/// tracks in an album can share a title, and a set of subsongs from one file
/// routinely do.
/// Rebuild the queue pane: the user-queued "play next" rows first, marked
/// with », then the context. Rebuilt whole rather than marked in place — the
/// user section shrinks every time a row of it plays, so a marker alone
/// cannot keep the pane honest.
fn refresh_queue(p: &player::Player, model: &VecModel<QueueRow>) {
    // Only what was hand-queued. Playing a console or a disc sets the playing
    // context so it walks in order, but that context is NOT the queue: the user
    // asked that selecting a list never fill the queue with all of it.
    let rows: Vec<QueueRow> = p
        .user_queue()
        .iter()
        .map(|t| QueueRow {
            title: SharedString::from(format!(
                "» {}",
                if t.title.is_empty() { t.path.as_str() } else { t.title.as_str() }
            )),
            subtitle: SharedString::from(tunante_core::i18n::tr("a continuación")),
            playing: false,
            queued: true,
            divider: false,
        })
        .collect();
    model.set_vec(rows);
}

fn sync_queue_marker(p: &player::Player, model: &Rc<VecModel<QueueRow>>) {
    refresh_queue(p, model);
}

/// How big a cover is ever drawn. Anything larger is memory nobody sees.
const MAX_ART_SIDE: u32 = 720;

/// The languages the settings selector cycles through: a stored code and the
/// name shown for it. `""` is "follow the system" (the UI localises the word
/// "Sistema" itself); the rest are native names, as language menus usually are.
/// `es` and `""`/system-Spanish both resolve to the bundled Spanish source.
const UI_LANGS: &[(&str, &str)] = &[
    ("", ""),
    ("es", "Español"),
    ("en", "English"),
    ("fr", "Français"),
    ("de", "Deutsch"),
    ("it", "Italiano"),
    ("pt", "Português"),
];

/// The name shown for a stored language code (empty for "system").
fn language_label(code: &str) -> &'static str {
    UI_LANGS.iter().find(|(c, _)| *c == code).map_or("", |(_, l)| *l)
}

/// The concrete language a stored code resolves to: `""` follows the system
/// locale, everything else is itself. May still be `es`/empty (the source).
fn resolved_language(code: &str) -> String {
    if code.is_empty() {
        ui_language_from_env()
    } else {
        code.to_string()
    }
}

/// Select the bundled translation for a stored code. `""` follows the system
/// locale; `""`/`es`/an unshipped locale all fall back to the Spanish source.
fn apply_language(code: &str) {
    let lang = resolved_language(code);
    if lang.is_empty() || lang == "es" {
        let _ = slint::select_bundled_translation("");
    } else {
        let _ = slint::select_bundled_translation(&lang);
    }
}

/// The UI language the system is set to: the primary subtag (`es_ES.UTF-8`
/// → `es`, `en-US` → `en`).
///
/// The locale variables first, as on any Linux desktop. When none is set —
/// a macOS or Windows app launched from the desktop has no `LANG` — the
/// platform's own answer through `sys_locale` (CoreFoundation, the Windows
/// user locale). Empty for the neutral `C`/`POSIX` locales or when nothing
/// at all is known, which leaves the bundled Spanish source. Without the
/// second step an English Mac opened its first run in Spanish with
/// "Sistema" selected, which read as a lie.
fn ui_language_from_env() -> String {
    fn primary(value: &str) -> Option<String> {
        let base = value.split('.').next().unwrap_or("");
        if base.is_empty() || base == "C" || base == "POSIX" {
            return None;
        }
        let primary = base.split(['_', '-', '@']).next().unwrap_or("");
        (!primary.is_empty()).then(|| primary.to_ascii_lowercase())
    }
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Some(p) = std::env::var(var).ok().as_deref().and_then(primary) {
            return p;
        }
    }
    sys_locale::get_locale().as_deref().and_then(primary).unwrap_or_default()
}

/// Whether the window had the keyboard, as winit last reported, and when it
/// last lost it. Kept from `WindowEvent::Focused` in the hook `main` installs.
#[derive(Clone, Copy, Default)]
struct Focus {
    has: bool,
    lost_at: Option<std::time::Instant>,
}

thread_local! {
    static FOCUS: std::cell::Cell<Focus> = std::cell::Cell::new(Focus::default());
}

fn note_focus(has: bool) {
    FOCUS.with(|f| {
        let mut cur = f.get();
        if cur.has && !has {
            cur.lost_at = Some(std::time::Instant::now());
        }
        cur.has = has;
        f.set(cur);
    });
}

/// Was the window the one in front when the click began? Clicking the tray
/// can hand the keyboard to the panel (Windows' taskbar always takes it) a
/// moment before the click arrives here, so a window that lost focus that
/// recently still counts as having had it.
fn had_focus() -> bool {
    FOCUS.with(|f| {
        let cur = f.get();
        cur.has || cur.lost_at.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(1))
    })
}

/// The tray's left-click and Mostrar/Ocultar. The window in front goes away;
/// a hidden one comes back, re-centred on what is playing, the way reopening
/// always has; and one that is up but buried or minimized is brought to the
/// front rather than hidden — hiding it made the click look like it did
/// nothing, and the next one brought it back behind the browser.
fn toggle_window(ui: &AppWindow) {
    use slint::winit_030::WinitWindowAccessor;

    let token = tray::take_activation_token();
    let window = ui.window();
    // Wayland will not let a window raise itself: without the host's token a
    // buried window can only be hidden, as before.
    let wayland = window
        .with_winit_window(|w| {
            use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
            w.window_handle().is_ok_and(|h| matches!(h.as_raw(), RawWindowHandle::Wayland(_)))
        })
        .unwrap_or(false);
    let can_raise = token.is_some() || !wayland;
    if window.is_visible() && !window.is_minimized() && (had_focus() || !can_raise) {
        let _ = window.hide();
        note_focus(false);
        return;
    }

    if window.is_visible() {
        window.set_minimized(false);
    } else {
        let _ = window.show();
        if !ui.get_now_path().is_empty() {
            // Re-centre on the playing track — but on the next event-loop turn,
            // not now: this runs from the tray poll inside `player.borrow_mut()`,
            // and `on_now_clicked` borrows the player again. Deferring lets the
            // mutable borrow drop first, or the re-entrant borrow panics.
            let weak = ui.as_weak();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.invoke_now_clicked();
                }
            });
        }
    }

    // To the front. After a show the winit window may not exist until the
    // loop turns, hence the wait for it; for a window already up it is there.
    let weak = ui.as_weak();
    let _ = slint::spawn_local(async move {
        let Some(ui) = weak.upgrade() else { return };
        if ui.window().winit_window().await.is_err() {
            return;
        }
        match token {
            Some(token) => {
                activation::activate(ui.window(), &token);
            }
            None => {
                ui.window().with_winit_window(|w| w.focus_window());
            }
        }
    });
}

fn push_now_playing(ui: &AppWindow, p: &player::Player) {
    let art_path = p.current().map(|t| t.path.clone());
    refresh_artwork(ui, art_path.as_deref(), MAX_ART_SIDE);

    ui.set_shuffle(p.shuffle());
    ui.set_repeat(match p.repeat() {
        tunante_core::RepeatMode::Off => 0,
        tunante_core::RepeatMode::All => 1,
        tunante_core::RepeatMode::One => 2,
    });

    ui.set_window_title(SharedString::from(match p.current().filter(|_| ui.get_titlebar_track()) {
        Some(t) => {
            let title = if t.title.is_empty() { t.path.as_str() } else { t.title.as_str() };
            if t.artist.is_empty() {
                format!("{title} — Tunante")
            } else {
                format!("{title} - {} — Tunante", t.artist)
            }
        }
        None => String::new(),
    }));
    ui.set_now_rating(p.current().map(|t| t.rating).unwrap_or(0));
    let star_mode = ui.get_star_display_mode();
    ui.set_now_stars(SharedString::from(
        p.current().map(|t| stars_for_mode(t.rating, star_mode)).unwrap_or_default(),
    ));

    match p.current() {
        Some(t) => {
            ui.set_now_title(SharedString::from(if t.title.is_empty() {
                t.path.as_str()
            } else {
                t.title.as_str()
            }));
            ui.set_now_artist(SharedString::from(t.artist.as_str()));
            ui.set_now_album(SharedString::from(t.album.as_str()));
            // The library marks its own row from this, rather than the rows
            // carrying a flag: they are rebuilt in five places and none of them
            // would hear about a track change.
            ui.set_now_path(SharedString::from(t.path.as_str()));
        }
        None => {
            ui.set_now_title(tunante_core::i18n::tr("Nada sonando").into());
            ui.set_now_artist(SharedString::new());
            ui.set_now_album(SharedString::new());
            ui.set_now_path(SharedString::new());
        }
    }
    ui.set_playing(p.is_playing());

    // The landscape now-playing view lists the whole playing context and keeps
    // the current track centred. The index moves every track; the rows only
    // when the context itself changes, so rebuild them only when the count no
    // longer matches — a track change within one album is not a new list.
    // The carousel's neighbours: what ◀◀ / ▶▶ would play, from the same walk.
    let card = |t: Option<&tunante_core::db::models::Track>| -> (String, String, String, Option<String>) {
        match t {
            Some(t) => (
                if t.title.is_empty() { t.path.rsplit('/').next().unwrap_or("").to_string() } else { t.title.clone() },
                t.artist.clone(),
                t.album.clone(),
                Some(t.path.clone()),
            ),
            None => (String::new(), String::new(), String::new(), None),
        }
    };
    let (nt, na, nb, np) = card(p.queue().peek_next());
    ui.set_next_title(nt.into());
    ui.set_next_artist(na.into());
    ui.set_next_album(nb.into());
    let (na_art, na_back) = load_artwork(np.as_deref(), MAX_ART_SIDE).unwrap_or_default();
    ui.set_next_art(na_art);
    ui.set_next_backdrop(na_back);
    let (pt, pa, pb, pp) = card(p.queue().peek_prev());
    ui.set_prev_title(pt.into());
    ui.set_prev_artist(pa.into());
    ui.set_prev_album(pb.into());
    let (pa_art, pa_back) = load_artwork(pp.as_deref(), MAX_ART_SIDE).unwrap_or_default();
    ui.set_prev_art(pa_art);
    ui.set_prev_backdrop(pa_back);

    // «Lista»: the playlist in real playback order — everything up to and
    // including the current track, then what was prioritised by hand (the last
    // of those carries the rule), then the rest of the playlist. The current
    // row's index is unchanged by the insertion, so centring still works.
    let tracks = p.queue().tracks();
    let queued = p.user_queue();
    let idx = p.current_index();
    ui.set_context_index(idx.map(|i| i as i32).unwrap_or(-1));
    let row_of = |t: &tunante_core::db::models::Track, queued: bool, divider: bool| QueueRow {
        title: SharedString::from(if t.title.is_empty() { t.path.as_str() } else { t.title.as_str() }),
        subtitle: SharedString::from(if !t.artist.is_empty() { t.artist.as_str() } else { t.album.as_str() }),
        playing: false,
        queued,
        divider,
    };
    let split = idx.map(|i| i + 1).unwrap_or(0).min(tracks.len());
    let mut rows: Vec<QueueRow> = Vec::with_capacity(tracks.len() + queued.len());
    rows.extend(tracks[..split].iter().map(|t| row_of(t, false, false)));
    for (k, t) in queued.iter().enumerate() {
        rows.push(row_of(t, true, k + 1 == queued.len()));
    }
    rows.extend(tracks[split..].iter().map(|t| row_of(t, false, false)));
    ui.set_context_rows(ModelRc::from(Rc::new(VecModel::from(rows))));
}

fn generated_rows(n: usize) -> Vec<LibraryRow> {
    (0..n)
        .map(|i| {
            let is_folder = i % 12 == 0;
            LibraryRow {
                title: SharedString::from(if is_folder {
                    format!("Folder {}", i / 12)
                } else {
                    format!("Track {i:06} — a title long enough to need eliding")
                }),
                subtitle: SharedString::from(if is_folder {
                    "11 items".to_string()
                } else {
                    format!("{}:{:02}", i % 5 + 1, i % 60)
                }),
                depth: (i % 3) as i32,
                is_folder,
                expanded: is_folder && i % 24 == 0,
                path: SharedString::new(),
                kind: 0,
                state: 0,
                state_text: SharedString::new(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tunante_core::db::models::Track;

    /// mini's first test, and it exists because of a bug that could not fail
    /// loudly: a row's `path` is not always a path, and everything downstream
    /// resolves it as one. When the encoding and the resolver disagree the only
    /// symptom is a long-press that does nothing at all.
    fn db_with(paths: &[(&str, &str)]) -> (std::path::PathBuf, Database) {
        // The counter matters: tests run in parallel threads of one process,
        // so the pid alone gives every test the same file to fight over.
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let mut file = std::env::temp_dir();
        file.push(format!(
            "tunante-test-{}-{}.db",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&file);
        let db = Database::new(&file).expect("open");
        for (path, album) in paths {
            // Written out rather than derived from a Default: if a field is
            // added to Track, this should stop compiling and be looked at.
            let t = Track {
                id: (*path).to_string(),
                path: (*path).to_string(),
                title: (*path).to_string(),
                artist: String::new(),
                album: (*album).to_string(),
                album_artist: String::new(),
                track_number: None,
                disc_number: None,
                duration_ms: 1000,
                sample_rate: None,
                channels: None,
                bitrate: None,
                codec: "test".into(),
                file_size: 0,
                has_artwork: false,
                rating: 0,
                modified_at: 0,
                ..Default::default()
            };
            db.insert_track(&t).expect("insert");
        }
        (file, db)
    }

    #[test]
    fn a_game_row_resolves_to_the_tracks_of_that_game() {
        let (file, db) = db_with(&[
            ("/m/FF7 Disco 1/a.psf", "Final Fantasy VII"),
            ("/m/FF7 Disco 2/b.psf", "Final Fantasy VII"),
            ("/m/otro/c.psf", "Chrono Trigger"),
        ]);
        let roots = vec![std::path::PathBuf::from("/m")];

        // What a long press on a game tile hands over.
        let got = tracks_for_path(&db, &roots, "juego:Final Fantasy VII", true);
        let mut paths: Vec<_> = got.iter().map(|t| t.path.as_str()).collect();
        paths.sort();
        assert_eq!(paths, ["/m/FF7 Disco 1/a.psf", "/m/FF7 Disco 2/b.psf"]);

        let _ = std::fs::remove_file(file);
    }

    /// The path the screen walks, which the resolver test above does not cover.
    ///
    /// Tapping a game pushes the grid cell's `path` onto `nav`, and from there
    /// two different things read it back: the breadcrumb and the track list.
    /// Both strip the prefix, and if either forgot to, entering a game would
    /// show an empty level or a crumb reading "juego:Xenogears" -- neither of
    /// which any test here would have noticed. mini has no way to be clicked
    /// from a script under Wayland, so this stands in for the click.
    #[test]
    fn entering_a_game_from_the_grid_shows_its_tracks_and_its_name() {
        let (file, db) = db_with(&[
            ("/m/disc1/a.psf", "Xenogears"),
            ("/m/disc2/b.psf", "Xenogears"),
            ("/m/otro/c.psf", "Chrono Cross"),
        ]);
        let mut tree = library::Tree::new(vec![std::path::PathBuf::from("/m")]);
        tree.mode = library::Mode::Games;

        // What the grid put on the cell, verbatim.
        tree.nav.push("juego:Xenogears".to_string());

        assert_eq!(tree.crumb(), "Xenogears");
        let rows = tree.grid_tracks(&db, library::Mode::Games);
        let mut paths: Vec<&str> = rows.iter().map(|r| r.path.as_str()).collect();
        paths.sort();
        assert_eq!(paths, ["/m/disc1/a.psf", "/m/disc2/b.psf"]);

        let _ = std::fs::remove_file(file);
    }

    /// Like `db_with`, but classified: `console_id` is NOT a column on
    /// `tracks`, it is derived from the codec and the path and cached in
    /// `track_classification`. So the codec has to be a real one and the pass
    /// has to be run — a track with no console is not game music, and
    /// `games::index` skips it.
    fn db_with_console(rows: &[(&str, &str, &str)]) -> (std::path::PathBuf, Database) {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let mut file = std::env::temp_dir();
        file.push(format!(
            "tunante-test-con-{}-{}.db",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&file);
        let db = Database::new(&file).expect("open");
        for (path, album, codec) in rows {
            let t = Track {
                id: (*path).to_string(),
                path: (*path).to_string(),
                title: (*path).to_string(),
                artist: String::new(),
                album: (*album).to_string(),
                album_artist: String::new(),
                duration_ms: 1000,
                codec: (*codec).to_string(),
                ..Default::default()
            };
            db.insert_track(&t).expect("insert");
        }
        db.reclassify_all().expect("classify");
        (file, db)
    }

    /// "Abrir en rejilla" has to reach a grid.
    ///
    /// A console's level 1 was its whole track list, flat, so the one sidebar
    /// entry that says "rejilla" was the one that could not show one: it landed
    /// on rows drawn exactly like the tree. This walks the two steps that menu
    /// takes — into the console, then into a game — because nothing else in
    /// this app reaches that level on the desktop.
    #[test]
    fn a_console_opens_onto_a_grid_of_its_games() {
        // Two folders for one game on purpose: the cards come from the games
        // index, so this is one card, not two.
        let (file, db) = db_with_console(&[
            ("/m/SMB Disco 1/a.nsf", "Super Mario Bros", "nsf"),
            ("/m/SMB Disco 2/b.nsf", "Super Mario Bros", "nsf"),
            ("/m/Zelda/c.nsf", "Zelda", "nsf"),
            ("/m/Chrono/d.spc", "Chrono Trigger", "spc"),
        ]);
        let mut tree = library::Tree::new(vec![std::path::PathBuf::from("/m")]);
        tree.mode = library::Mode::Consoles;
        tree.nav.push("consola:nes".to_string());

        let cells = tree
            .grid(&db, library::Mode::Consoles)
            .expect("a console opens onto a GRID, not a list");
        let mut titles: Vec<&str> = cells.iter().map(|c| c.title.as_str()).collect();
        titles.sort();
        assert_eq!(titles, ["Super Mario Bros", "Zelda"], "another console leaked in");
        assert!(
            cells.iter().all(|c| c.path.starts_with("juego:")),
            "cards must be keyed like the Juegos grid's, or opening one resolves nothing"
        );
        // A rip split across two folders is ONE card, as it is in Juegos —
        // which is why these come from the games index and not from read_dir.
        assert_eq!(cells.len(), 2);

        // One step further: the game's tracks, addressed by the card's key
        // while the view is still Consolas. That mismatch is what used to make
        // `grid_tracks` read "juego:Super Mario Bros" as a directory.
        tree.nav.push("juego:Super Mario Bros".to_string());
        assert!(
            tree.grid(&db, library::Mode::Consoles).is_none(),
            "a game's tracks are a list, not a grid"
        );
        assert_eq!(tree.crumb(), "Super Mario Bros");
        let rows = tree.grid_tracks(&db, library::Mode::Consoles);
        let mut paths: Vec<&str> = rows.iter().map(|r| r.path.as_str()).collect();
        paths.sort();
        assert_eq!(paths, ["/m/SMB Disco 1/a.nsf", "/m/SMB Disco 2/b.nsf"]);

        let _ = std::fs::remove_file(file);
    }

    /// The "con fondo" backdrop is actually blurred.
    ///
    /// It shipped without the blur — Slint has no filter for it, so the mode
    /// drew the same cover sharp behind itself and the artwork's edge vanished
    /// into a darker copy of its own contents. A hard black/white edge is the
    /// cheapest way to prove a blur happened: nothing in the source is grey, so
    /// any grey at all can only have come from neighbouring pixels being mixed.
    #[test]
    fn the_cover_backdrop_is_blurred_not_just_dimmed() {
        let mut src = image::RgbaImage::new(160, 160);
        for (x, _y, px) in src.enumerate_pixels_mut() {
            *px = if x < 80 {
                image::Rgba([0, 0, 0, 255])
            } else {
                image::Rgba([255, 255, 255, 255])
            };
        }
        let src = image::DynamicImage::ImageRgba8(src);

        let out = backdrop_pixels(&src);
        assert!(
            out.width() <= BACKDROP_SIDE && out.height() <= BACKDROP_SIDE,
            "the backdrop is drawn stretched and must stay a thumbnail"
        );

        // Down the middle row: how many pixels are neither black nor white.
        let mid = out.height() / 2;
        let greys = (0..out.width())
            .map(|x| out.get_pixel(x, mid).0[0])
            .filter(|v| *v > 24 && *v < 231)
            .count();
        assert!(
            greys >= 8,
            "only {greys} mixed pixels across the edge — that is a sharp copy, not a blur"
        );
    }

    /// A crumb is a name here, not a path, so it must not be cut at a slash.
    #[test]
    fn a_game_name_with_a_slash_survives_the_crumb() {
        let mut tree = library::Tree::new(vec![std::path::PathBuf::from("/m")]);
        tree.nav.push("juego:Hack//Sign".to_string());
        assert_eq!(tree.crumb(), "Hack//Sign");
    }

    /// The regression itself: without the prefix this returned nothing, because
    /// a game name is not a directory and never will be one.
    #[test]
    fn a_bare_game_name_is_not_mistaken_for_a_directory() {
        let (file, db) = db_with(&[("/m/x/a.psf", "Final Fantasy VII")]);
        let roots = vec![std::path::PathBuf::from("/m")];
        assert!(tracks_for_path(&db, &roots, "Final Fantasy VII", true).is_empty());
        let _ = std::fs::remove_file(file);
    }

    /// Pinning /a/b must narrow to that subtree and nothing else: not /a/bc,
    /// and the #n suffix of a multi-track rip must not confuse the boundary.
    #[test]
    fn a_pinned_folder_narrows_to_its_subtree_only() {
        let mk = |path: &str| Track {
            id: path.to_string(),
            path: path.to_string(),
            title: path.to_string(),
            artist: String::new(),
            album: String::new(),
            album_artist: String::new(),
            track_number: None,
            disc_number: None,
            duration_ms: 1000,
            sample_rate: None,
            channels: None,
            bitrate: None,
            codec: "test".into(),
            file_size: 0,
            has_artwork: false,
            rating: 0,
            modified_at: 0,
            game: String::new(),
            header_game: String::new(),
            console_id: String::new(),
        };
        let mut st = TableState {
            all: vec![
                mk("/a/b/inside.nsf"),
                mk("/a/b/deeper/also.nsf"),
                mk("/a/b/set.nsf#3"),
                mk("/a/bc/outside.nsf"),
                mk("/a/elsewhere.nsf"),
            ],
            scope: Scope::Folder("/a/b".to_string()),
            built: true,
            ..TableState::default()
        };
        let model = VecModel::from(Vec::<TableRow>::new());
        rebuild_table(&mut st, &model);
        let kept: Vec<_> = st.tracks.iter().map(|t| t.path.as_str()).collect();
        assert_eq!(
            kept,
            ["/a/b/deeper/also.nsf", "/a/b/inside.nsf", "/a/b/set.nsf#3"],
            "boundary or vgm-suffix handling broke"
        );
    }

    /// A Track for scope tests, fields spelled out for the same reason
    /// bare_track does: adding a field should stop this compiling.
    fn scoped(path: &str, console: &str, rating: i32) -> Track {
        Track {
            id: path.to_string(),
            path: path.to_string(),
            title: path.to_string(),
            artist: String::new(),
            album: String::new(),
            album_artist: String::new(),
            track_number: None,
            disc_number: None,
            duration_ms: 1000,
            sample_rate: None,
            channels: None,
            bitrate: None,
            codec: "test".into(),
            file_size: 0,
            has_artwork: false,
            rating,
            modified_at: 0,
            game: String::new(),
            header_game: String::new(),
            console_id: console.to_string(),
        }
    }

    /// A console scope keeps only that machine's tracks — the grande shell's
    /// sidebar console lands in the powerful table, not the phone grid.
    #[test]
    fn a_console_scope_keeps_only_that_machine() {
        let mut st = TableState {
            all: vec![
                scoped("/a.nsf", "nes", 0),
                scoped("/b.spc", "snes", 0),
                scoped("/c.nsf", "nes", 0),
            ],
            scope: Scope::Console("nes".to_string()),
            built: true,
            ..TableState::default()
        };
        let model = VecModel::from(Vec::<TableRow>::new());
        rebuild_table(&mut st, &model);
        let mut kept: Vec<_> = st.tracks.iter().map(|t| t.path.as_str()).collect();
        kept.sort();
        assert_eq!(kept, ["/a.nsf", "/c.nsf"]);
    }

    /// A playlist scope keeps its STORED ORDER under the sentinel sort, and
    /// resolves ids against the whole library — a track missing from the
    /// library just drops out rather than blanking the row.
    #[test]
    fn a_playlist_scope_keeps_its_order() {
        let mut st = TableState {
            all: vec![
                scoped("/x.nsf", "nes", 0),
                scoped("/y.nsf", "nes", 0),
                scoped("/z.nsf", "nes", 0),
            ],
            scope: Scope::Playlist {
                // deliberately not library order, and one id that is gone
                ids: vec![
                    "/z.nsf".to_string(),
                    "/gone.nsf".to_string(),
                    "/x.nsf".to_string(),
                ],
                id: "pl1".to_string(),
            },
            sort_key: "__scope__".to_string(),
            built: true,
            ..TableState::default()
        };
        let model = VecModel::from(Vec::<TableRow>::new());
        rebuild_table(&mut st, &model);
        let kept: Vec<_> = st.tracks.iter().map(|t| t.path.as_str()).collect();
        assert_eq!(kept, ["/z.nsf", "/x.nsf"], "playlist order or id resolution broke");
    }

    /// A Track for the row menu's tests, fields spelled out for the same
    /// reason `scoped` does it.
    fn tagged(path: &str, artist: &str, album_artist: &str, album: &str, game: &str, console: &str) -> Track {
        Track {
            id: path.to_string(),
            path: path.to_string(),
            title: path.to_string(),
            artist: artist.to_string(),
            album: album.to_string(),
            album_artist: album_artist.to_string(),
            track_number: None,
            disc_number: None,
            duration_ms: 1000,
            sample_rate: None,
            channels: None,
            bitrate: None,
            codec: "test".into(),
            file_size: 0,
            has_artwork: false,
            rating: 0,
            modified_at: 0,
            game: game.to_string(),
            header_game: String::new(),
            console_id: console.to_string(),
        }
    }

    /// The row menu offers the name the SCOPE groups by, not the one the cell
    /// paints — and this is the whole reason `row_scope` exists.
    ///
    /// On a compilation the Artista column shows the track artist while the
    /// artist scope groups by the album artist. Offering what the cell shows
    /// would have opened a table with nothing in it, which is the kind of bug
    /// that looks like an empty library rather than a wrong lookup.
    #[test]
    fn the_artist_entry_offers_the_grouping_name_not_the_painted_cell() {
        let t = tagged("/a.mp3", "Nobuo Uematsu", "Varios Artistas", "FF7 OST", "", "");

        assert_eq!(cell_for(&t, "artist", false, 0), "Nobuo Uematsu", "the column paints the track artist");

        let (name, scope) = row_scope(&t, "artist").expect("an artist entry");
        assert_eq!(name, "Varios Artistas");
        assert_eq!(scope, Scope::Artist("Varios Artistas".to_string()));

        // And why it matters: the painted name finds nothing.
        assert!(
            tunante_core::artists::tracks_of(std::slice::from_ref(&t), "Nobuo Uematsu").is_empty(),
            "the cell's name would have opened an empty table"
        );
        assert_eq!(
            tunante_core::artists::tracks_of(std::slice::from_ref(&t), &name).len(),
            1
        );
    }

    /// The console entry carries the key the scope filters on, while the words
    /// stay the translated label — and an unclassified track has no console to
    /// offer at all.
    #[test]
    fn the_console_entry_carries_the_key_and_skips_the_unclassified() {
        let snes = tagged("/b.spc", "", "", "", "", "snes");
        let (label, scope) = row_scope(&snes, "console").expect("a console entry");
        assert_eq!(scope, Scope::Console("snes".to_string()));
        assert_eq!(label, table_console_label(&snes), "the words are the label, not the key");

        let loose = tagged("/c.mp3", "Alcest", "", "Souvenirs", "", "");
        assert!(row_scope(&loose, "console").is_none(), "«Otros» is noise, not an offer");
    }

    /// An untagged rip still gets a game entry: `game_of` falls back to the
    /// album, so the menu offers what the Juegos grid would file it under even
    /// where the Juego column is blank.
    #[test]
    fn an_untagged_rip_still_offers_its_game() {
        let t = tagged("/d.psf", "", "", "Chrono Trigger", "", "psx");
        assert_eq!(cell_for(&t, "game", false, 0), "", "the column has nothing to paint");
        let (name, scope) = row_scope(&t, "game").expect("a game entry");
        assert_eq!(name, "Chrono Trigger");
        assert_eq!(scope, Scope::Game("Chrono Trigger".to_string()));
    }

    /// The album scope is the TAG, not the folder: that is what separates it
    /// from `Scope::Folder`, which is what the sidebar's «Álbumes» opens.
    #[test]
    fn an_album_scope_keeps_only_that_tag() {
        let mut st = TableState {
            all: vec![
                tagged("/one/a.mp3", "", "", "Souvenirs", "", ""),
                tagged("/two/b.mp3", "", "", "Souvenirs", "", ""),
                tagged("/one/c.mp3", "", "", "Écailles", "", ""),
            ],
            scope: Scope::Album("Souvenirs".to_string()),
            built: true,
            ..TableState::default()
        };
        let model = VecModel::from(Vec::<TableRow>::new());
        rebuild_table(&mut st, &model);
        let mut kept: Vec<_> = st.tracks.iter().map(|t| t.path.as_str()).collect();
        kept.sort();
        assert_eq!(
            kept,
            ["/one/a.mp3", "/two/b.mp3"],
            "an album split across two folders is still one album"
        );
    }

    // --- The queue is the list on screen, top to bottom ---------------------

    fn track(path: &str, artist: &str, number: Option<i32>) -> Track {
        Track {
            id: path.to_string(),
            path: path.to_string(),
            title: tunante_core::vgm_path::parse_vgm_path(path)
                .0
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_string(),
            artist: artist.to_string(),
            track_number: number,
            duration_ms: 1000,
            codec: "test".into(),
            ..Default::default()
        }
    }

    fn row(path: &str, is_folder: bool, expanded: bool) -> library::Row {
        library::Row {
            label: path.to_string(),
            detail: String::new(),
            depth: 0,
            is_folder,
            expanded,
            path: path.to_string(),
        }
    }

    fn paths(tracks: &[Track]) -> Vec<&str> {
        tracks.iter().map(|t| t.path.as_str()).collect()
    }

    /// The bug this whole thing is about: the tree draws a folder's own files
    /// by name, and the queue used to be the folder by tag number, subfolders
    /// swept in. The next song was often one nobody could see.
    #[test]
    fn a_folder_queues_as_the_tree_draws_it() {
        let mut file = std::env::temp_dir();
        file.push(format!("tunante-test-ctx-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let db = Database::new(&file).expect("open");
        for t in [
            track("/m/a/02.mp3", "", Some(1)),
            track("/m/a/01.mp3", "", Some(2)),
            track("/m/a/sub/00.mp3", "", Some(1)),
            track("/m/a/x.nsf#2", "", Some(1)),
            track("/m/a/x.nsf#1", "", Some(9)),
        ] {
            db.insert_track(&t).expect("insert");
        }
        let got = library::folder_context(&db, "/m/a");
        let _ = std::fs::remove_file(&file);
        assert_eq!(
            paths(&got),
            ["/m/a/01.mp3", "/m/a/02.mp3", "/m/a/x.nsf#1", "/m/a/x.nsf#2"],
            "by file, subsongs by number, and nothing from the subfolder"
        );
    }

    /// A click in the tree queues the rows of its own folder, in row order —
    /// not the rows of an open subfolder drawn in between — and a file folded
    /// under one row brings all its subsongs, in order, where that row is.
    #[test]
    fn a_tree_click_queues_its_own_folder() {
        let all = [
            track("/m/a/01.mp3", "", None),
            track("/m/a/x.nsf#2", "", None),
            track("/m/a/x.nsf#1", "", None),
            track("/m/a/sub/00.mp3", "", None),
            track("/m/a/zz.mp3", "", None),
        ];
        let rows = [
            row("/m/a", true, true),
            row("/m/a/sub", true, true),
            row("/m/a/sub/00.mp3", false, false),
            row("/m/a/01.mp3", false, false),
            row("/m/a/x.nsf", true, false),
            row("/m/a/zz.mp3", false, false),
        ];
        let got = library::context_for(&rows, &all, "/m/a/01.mp3", true);
        assert_eq!(paths(&got), ["/m/a/01.mp3", "/m/a/x.nsf#1", "/m/a/x.nsf#2", "/m/a/zz.mp3"]);
    }

    /// Search results come from many folders and are one list all the same.
    #[test]
    fn a_search_queues_its_results() {
        let all = [track("/m/a/01.mp3", "", None), track("/m/b/02.mp3", "", None)];
        let rows = [row("/m/b/02.mp3", false, false), row("/m/a/01.mp3", false, false)];
        let got = library::context_for(&rows, &all, "/m/a/01.mp3", false);
        assert_eq!(paths(&got), ["/m/b/02.mp3", "/m/a/01.mp3"]);
    }

    /// A table of five, two artists tied, for the queue to follow.
    fn five() -> TableState {
        let mut st = TableState::default();
        st.all = vec![
            track("/m/d.mp3", "Bea", None),
            track("/m/a.mp3", "Ana", None),
            track("/m/c.mp3", "Bea", None),
            track("/m/b.mp3", "Ana", None),
            track("/m/e.mp3", "Cid", None),
        ];
        st
    }

    fn rebuilt(st: &mut TableState) {
        rebuild_table(st, &VecModel::from(Vec::<TableRow>::new()));
    }

    /// Sorting after pressing play: the queue is the rows in their new order,
    /// ties landing exactly where they landed on screen.
    #[test]
    fn the_queue_follows_a_sort() {
        let mut st = five();
        rebuilt(&mut st);
        let queue = st.tracks.clone();
        st.sort_key = "artist".into();
        st.asc = false;
        rebuilt(&mut st);
        let (rows, place) = table_queue(&st, &queue, Some(&track("/m/c.mp3", "Bea", None))).unwrap();
        assert_eq!(paths(&rows), paths(&st.tracks));
        assert_eq!(place, library::Place::At("/m/c.mp3".into()));
    }

    /// A filter narrows the queue to what it shows; one that hides the playing
    /// track leaves it playing, and what comes next is the first visible row
    /// that followed it in the whole list.
    #[test]
    fn a_filter_that_hides_the_playing_track_resumes_after_it() {
        let mut st = five();
        rebuilt(&mut st); // by title: a b c d e
        let queue = st.tracks.clone();
        st.filter = "Bea".into(); // leaves c d
        rebuilt(&mut st);
        let (rows, place) = table_queue(&st, &queue, Some(&track("/m/b.mp3", "Ana", None))).unwrap();
        assert_eq!(paths(&rows), ["/m/c.mp3", "/m/d.mp3"]);
        assert_eq!(place, library::Place::ResumeAt(0), "after b comes c, the first shown");

        let (_, place) = table_queue(&st, &rows, Some(&track("/m/e.mp3", "Cid", None))).unwrap();
        assert_eq!(place, library::Place::ResumeAt(2), "nothing shown comes after e");
    }

    /// Clearing the filter puts the whole list back, from where playback is.
    #[test]
    fn clearing_the_filter_widens_the_queue_again() {
        let mut st = five();
        st.filter = "Bea".into();
        rebuilt(&mut st);
        let queue = st.tracks.clone();
        st.filter.clear();
        rebuilt(&mut st);
        let (rows, place) = table_queue(&st, &queue, Some(&track("/m/c.mp3", "Bea", None))).unwrap();
        assert_eq!(paths(&rows), ["/m/a.mp3", "/m/b.mp3", "/m/c.mp3", "/m/d.mp3", "/m/e.mp3"]);
        assert_eq!(place, library::Place::At("/m/c.mp3".into()));
    }

    /// A queue that is not this table's list any more is left alone.
    #[test]
    fn a_queue_from_elsewhere_does_not_follow_the_table() {
        let mut st = TableState::default();
        st.all = vec![track("/m/a.mp3", "", None)];
        st.scope = Scope::Tree("/m".into());
        rebuilt(&mut st);
        let queue = vec![track("/m/a.mp3", "", None), track("/other/b.mp3", "", None)];
        assert!(table_queue(&st, &queue, None).is_none());
    }

    /// The library's search narrowing the list keeps what plays next among
    /// what is shown, in the order it was.
    #[test]
    fn a_search_that_hides_the_playing_track_resumes_after_it() {
        let old = [track("/m/a", "", None), track("/m/b", "", None), track("/m/c", "", None), track("/m/d", "", None)];
        let new = [track("/m/a", "", None), track("/m/d", "", None)];
        let b = track("/m/b", "", None);
        assert_eq!(library::place_in(&new, &old, Some(&b), None), library::Place::ResumeAt(1));
        assert_eq!(library::place_in(&new, &old, Some(&old[3]), None), library::Place::At("/m/d".into()));
        assert_eq!(library::place_in(&new, &old, None, None), library::Place::Fresh);
    }

    /// Narrowed twice with the playing track hidden both times: the second
    /// search resumes from where the first was resuming.
    #[test]
    fn narrowing_again_keeps_resuming_from_the_same_place() {
        let old = [track("/m/a", "", None), track("/m/c", "", None), track("/m/d", "", None)];
        let new = [track("/m/d", "", None)];
        let hidden = track("/m/b", "", None);
        // `old` was resuming at c (row 1); c is gone too, d follows.
        assert_eq!(library::place_in(&new, &old, Some(&hidden), Some(1)), library::Place::ResumeAt(0));
        // Nothing after the resume point survives: the list ends there.
        assert_eq!(library::place_in(&[track("/m/a", "", None)], &old, Some(&hidden), Some(1)), library::Place::ResumeAt(1));
    }

    /// A title becomes a file name every system accepts.
    #[test]
    fn a_title_becomes_a_safe_file_name() {
        assert_eq!(safe_file_name("AC/DC: Back?"), "AC_DC_ Back_");
        assert_eq!(safe_file_name("Ending. "), "Ending");
        assert_eq!(safe_file_name("  "), "track");
        assert_eq!(safe_file_name("テーマ"), "テーマ");
    }

    /// The batch folder's files sort the way the selection was drawn, the
    /// number widening only past 99.
    #[test]
    fn batch_files_are_numbered_in_order() {
        assert_eq!(batch_file_name(0, 3, "Intro"), "01 - Intro.mp3");
        assert_eq!(batch_file_name(11, 150, "Boss"), "012 - Boss.mp3");
    }

    /// The folder is named after the album the tracks share, and after
    /// nothing in particular when they share none. A rip with no album tag
    /// is filed under its game.
    #[test]
    fn the_batch_folder_takes_the_shared_album() {
        let mut a = track("/m/a.spc", "", None);
        a.game = "Chrono Trigger".into();
        let b = Track { path: "/m/b.spc".into(), ..a.clone() };
        let same = [export_request(&a, 2, 8000, None), export_request(&b, 2, 8000, None)];
        assert_eq!(same[0].album, "Chrono Trigger");
        assert_eq!(batch_folder_name(&same), "Chrono Trigger");

        let mut c = b.clone();
        c.album = "Otro".into();
        let mixed = [export_request(&a, 2, 8000, None), export_request(&c, 2, 8000, None)];
        assert!(batch_folder_name(&mixed).starts_with("Tunante - "));
    }
}
