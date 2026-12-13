//! WikiHelp desktop app: a tray icon, a click-through overlay and a global hold/tap talk key
//! (PLAN steps 9–11), wired to the microphone and Whisper (`voice`) and the answerer (`answer`)
//! through the `wikihelp-core` traits (step 14), with a settings window that changes all of it
//! while the app runs (step 16), a first-run setup window (keys, the wiki database built from
//! the .zim, the speech model) and a GPU crash guard (step 17; see `setup`, `gpu_guard`). The
//! per-user installer is built with `app/scripts/package.ps1`.
//!
//! Single instance: a second launch exits at once. Flags (see `cli`): `--data-dir <folder>`
//! (where wiki.db, models/ and stage.json are; development: `--data-dir data`), `--tts
//! <openai|piper|off>` (spoken replies for this run, overriding settings.json), `--demo` (one
//! canned question on the overlay, with stand-ins for every service), `--ask <question>` (a
//! typed question through the real answerer), `--any-window` (debug builds: take the talk key in
//! every window, for testing without the game).
//!
//! Each question prints one timing line to the console (see `timing`).

// No console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod cli;
mod commands;
mod controller;
mod gpu_guard;
mod holdtap;
#[cfg(windows)]
mod hook;
mod keys;
mod keystore;
mod overlay;
mod prefs;
mod services;
mod settings_window;
mod setup;
mod slot;
mod speech;
mod status;
mod stubs;
mod switch;
#[cfg(test)]
mod test_zim;
mod timing;
mod tray;
mod window;

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tauri::{Manager, RunEvent};
use wikihelp_core::{Settings, paths};

use crate::cli::Args;
use crate::commands::{AppState, PAGE_READY};
use crate::controller::Controller;
use crate::holdtap::HoldSetting;
use crate::overlay::Overlay;
use crate::prefs::Prefs;
use crate::services::Live;
use crate::window::WindowSurface;

/// `settings.json` in the config folder, if there is one.
fn settings_path() -> Option<PathBuf> {
    paths::app_config_dir().map(|dir| dir.join(paths::SETTINGS_FILE))
}

fn load_settings(path: Option<&PathBuf>) -> Settings {
    let Some(path) = path else {
        eprintln!("settings: no config folder; using defaults (changes won't be saved)");
        return Settings::default();
    };
    if path.is_file() {
        eprintln!("settings: {}", path.display());
    } else {
        eprintln!("settings: {} (not there; defaults)", path.display());
    }
    match Settings::load_with_warnings(path) {
        Ok((settings, warnings)) => {
            // Each field with an invalid value keeps its default; the rest of the file applies.
            for warning in warnings {
                eprintln!("settings: {warning}");
            }
            settings
        }
        Err(e) => {
            eprintln!("settings: {e}; using defaults");
            Settings::default()
        }
    }
}

/// `settings` are the saved settings; `--tts` and `--data-dir` are applied on top for this run
/// only, never saved.
fn setup(
    app: &mut tauri::App,
    settings: Settings,
    settings_file: Option<PathBuf>,
    args: Args,
) -> Result<(), Box<dyn std::error::Error>> {
    let handle = app.handle().clone();
    let window = window::create(&handle, &settings.overlay)?;
    let overlay = Arc::new(Overlay::new(WindowSurface::new(&window)?));

    let live = if args.demo {
        if args.data_dir.is_some() || args.tts.is_some() {
            eprintln!("--demo uses stand-ins for every service; --data-dir and --tts are not used");
        }
        None
    } else {
        // Which saved keys weren't shown to work: next to settings.json, never a key.
        let marks = paths::app_config_dir().map(|dir| dir.join(keystore::MARKS_FILE));
        Some(Live::start(
            &settings,
            args.data_dir.as_deref(),
            args.tts,
            Arc::new(keystore::CredentialStore),
            keystore::Marks::load(marks),
        ))
    };
    let services = match &live {
        Some(live) => live.services(),
        None => Arc::new(stubs::services()),
    };
    let hold = hold_setting(&settings);
    let controller = Controller::new(Arc::clone(&services), Arc::clone(&overlay));
    app.manage(AppState {
        style: Mutex::new(settings.overlay.clone()),
        overlay: Arc::clone(&overlay),
        prefs: Prefs::new(settings_file, settings.clone()),
        services,
        live,
        hold: hold.clone(),
        applied: tokio::sync::Mutex::new(0),
    });
    tray::create(&handle)?;
    // First-run setup, while something essential is missing (not with --demo).
    if let Some(live) = app.state::<AppState>().live.clone() {
        setup::at_start(&handle, live.missing());
    }

    if args.demo {
        demo(controller.clone());
    }
    if let Some(question) = args.ask {
        ask(controller.clone(), question);
    }
    if let Err(message) = start_hotkey(&settings, args.any_window, hold, controller) {
        eprintln!("hotkey: {message}");
        overlay.with(|m| m.show_error(message));
    }
    Ok(())
}

fn hold_setting(settings: &Settings) -> HoldSetting {
    let (hold, clamped) = holdtap::hold_threshold(settings.hold_threshold_ms);
    if clamped {
        eprintln!(
            "hotkey: hold_threshold_ms {} is outside {}–{} ms; using {} ms",
            settings.hold_threshold_ms,
            holdtap::MIN_HOLD.as_millis(),
            holdtap::MAX_HOLD.as_millis(),
            hold.as_millis()
        );
    }
    HoldSetting::new(hold)
}

/// `--any-window` (debug builds only): take the talk key in every window, to test it without
/// the game. Not a setting.
#[cfg(windows)]
fn hotkey_scope(any_window: bool) -> hook::Scope {
    if !any_window {
        return hook::Scope::Game;
    }
    if cfg!(debug_assertions) {
        eprintln!("hotkey: --any-window: the talk key is taken in every window");
        hook::Scope::AnyWindow
    } else {
        eprintln!("hotkey: --any-window is for development builds only; ignored");
        hook::Scope::Game
    }
}

/// Waits (up to 20 s) for the overlay page to load and ask for its first view.
fn wait_for_page() {
    let start = Instant::now();
    while !PAGE_READY.load(Ordering::Relaxed) && start.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `--demo`: plays one hold → "Listening…" → release → answer cycle a second after the overlay
/// page loads, without touching the keyboard, to check the overlay's look and placement alone.
fn demo(controller: Controller<WindowSurface>) {
    use holdtap::Action;
    std::thread::spawn(move || {
        wait_for_page();
        std::thread::sleep(Duration::from_secs(1));
        controller.handle(Action::StartRecording, Instant::now());
        std::thread::sleep(Duration::from_millis(300));
        controller.handle(Action::ShowListening, Instant::now());
        std::thread::sleep(Duration::from_millis(1_200));
        controller.handle(Action::FinishRecording, Instant::now());
    });
}

/// `--ask <question>`: asks a typed question once the overlay page has loaded, through the same
/// answerer and overlay as a spoken one (no microphone, no Whisper).
fn ask(controller: Controller<WindowSurface>, question: String) {
    std::thread::spawn(move || {
        wait_for_page();
        controller.ask_typed(question);
    });
}

/// Installs the keyboard hook and starts the thread that turns key events into actions.
fn start_hotkey(
    settings: &Settings,
    any_window: bool,
    hold: HoldSetting,
    controller: Controller<WindowSurface>,
) -> Result<(), String> {
    let key = keys::ScanKey::from_code(&settings.hotkey).unwrap_or_else(|| {
        eprintln!(
            "hotkey: unknown key {:?} in settings; using Backquote",
            settings.hotkey
        );
        keys::BACKQUOTE
    });
    let (events_tx, events_rx) = std::sync::mpsc::channel();

    #[cfg(windows)]
    hook::install(key, hotkey_scope(any_window), events_tx)?;
    #[cfg(not(windows))]
    {
        let _ = (key, any_window, events_tx);
        return Err("the talk key is only implemented on Windows".into());
    }

    std::thread::Builder::new()
        .name("hotkey".into())
        .spawn(move || controller::run(events_rx, hold, controller))
        .map_err(|e| format!("could not start the hotkey thread: {e}"))?;
    Ok(())
}

fn main() {
    let args = match cli::parse(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(message) => {
            if !message.is_empty() {
                eprintln!("{message}");
            }
            eprintln!("{}", cli::USAGE);
            std::process::exit(2);
        }
    };
    if !args.demo {
        // Before any model loads (see `voice::silence_native_logs`): whisper.cpp's own logging
        // would bury the timing lines.
        voice::silence_native_logs();
    }
    let settings_file = settings_path();
    let settings = load_settings(settings_file.as_ref());
    let app = tauri::Builder::default()
        // First, so a second launch exits before it makes a tray icon, a window or a hook. It
        // does nothing visible: the running copy carries on as it was.
        .plugin(tauri_plugin_single_instance::init(|_app, _args, _cwd| {
            eprintln!("WikiHelp is already running; a second launch was ignored");
        }))
        // "Choose file…" for the wiki database, used from Rust only (no page permissions).
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            commands::overlay_init,
            commands::settings_get,
            commands::settings_set,
            commands::settings_status,
            commands::settings_microphones,
            commands::settings_models,
            commands::key_save,
            commands::key_remove,
            commands::database_pick,
            commands::stage_reset,
            commands::settings_try_gpu,
            setup::setup_status,
            setup::setup_open_wiki_page,
            setup::setup_choose_zim,
            setup::setup_cancel_build,
            setup::setup_download_model,
            setup::setup_close,
        ])
        .setup(move |app| setup(app, settings, settings_file, args))
        .build(tauri::generate_context!())
        .expect("error while starting WikiHelp");
    app.run(|app, event| {
        if let RunEvent::Exit = event
            && let Some(state) = app.try_state::<AppState>()
        {
            // A change made in the last moment before quitting is still saved.
            state.prefs.flush();
            if let Some(live) = &state.live {
                live.exit();
            }
        }
    });
}
