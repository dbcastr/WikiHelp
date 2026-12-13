//! WikiHelp desktop app: a tray icon, a click-through overlay and a global hold/tap talk key
//! (PLAN steps 9–11), wired to the microphone and Whisper (`voice`) and the answerer (`answer`)
//! through the `wikihelp-core` traits (step 14).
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
mod controller;
mod holdtap;
#[cfg(windows)]
mod hook;
mod keys;
mod overlay;
mod services;
mod slot;
mod speech;
mod stubs;
mod timing;
mod tray;
mod window;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::Manager;
use wikihelp_core::{OverlaySettings, Settings, paths};

use crate::cli::Args;
use crate::controller::Controller;
use crate::overlay::{Overlay, View};
use crate::window::WindowSurface;

struct AppState {
    style: OverlaySettings,
    overlay: Arc<Overlay<WindowSurface>>,
}

/// What the overlay page needs when it loads.
#[derive(Serialize)]
struct OverlayInit {
    style: OverlaySettings,
    view: View,
}

/// Set once the overlay page has loaded and asked for its first view.
static PAGE_READY: AtomicBool = AtomicBool::new(false);

#[tauri::command]
fn overlay_init(state: tauri::State<'_, AppState>) -> OverlayInit {
    PAGE_READY.store(true, Ordering::Relaxed);
    OverlayInit {
        style: state.style.clone(),
        view: state.overlay.view(),
    }
}

fn load_settings() -> Settings {
    let Some(dir) = paths::app_config_dir() else {
        eprintln!("settings: no config folder; using defaults");
        return Settings::default();
    };
    let path = dir.join(paths::SETTINGS_FILE);
    if path.is_file() {
        eprintln!("settings: {}", path.display());
    } else {
        eprintln!("settings: {} (not there; defaults)", path.display());
    }
    match Settings::load_with_warnings(&path) {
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

fn setup(
    app: &mut tauri::App,
    settings: Settings,
    args: Args,
) -> Result<(), Box<dyn std::error::Error>> {
    let handle = app.handle().clone();
    let window = window::create(&handle, &settings.overlay)?;
    let overlay = Arc::new(Overlay::new(WindowSurface::new(&window)?));
    app.manage(AppState {
        style: settings.overlay.clone(),
        overlay: Arc::clone(&overlay),
    });
    tray::create(&handle)?;

    let services = if args.demo {
        if args.data_dir.is_some() || args.tts.is_some() {
            eprintln!("--demo uses stand-ins for every service; --data-dir and --tts are not used");
        }
        stubs::services()
    } else {
        services::start(
            &settings,
            args.data_dir.as_deref(),
            args.tts.map(cli::Tts::name),
        )
    };
    let controller = Controller::new(Arc::new(services), Arc::clone(&overlay));
    if args.demo {
        demo(controller.clone());
    }
    if let Some(question) = args.ask {
        ask(controller.clone(), question);
    }
    if let Err(message) = start_hotkey(&settings, args.any_window, controller) {
        eprintln!("hotkey: {message}");
        overlay.with(|m| m.show_error(message));
    }
    Ok(())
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
    controller: Controller<WindowSurface>,
) -> Result<(), String> {
    let key = keys::ScanKey::from_code(&settings.hotkey).unwrap_or_else(|| {
        eprintln!(
            "hotkey: unknown key {:?} in settings; using Backquote",
            settings.hotkey
        );
        keys::BACKQUOTE
    });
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
    let mut settings = load_settings();
    // `--tts` overrides the settings file for this run.
    if let Some(tts) = args.tts {
        tts.apply(&mut settings.voice);
    }
    tauri::Builder::default()
        // First, so a second launch exits before it makes a tray icon, a window or a hook. It
        // does nothing visible: the running copy carries on as it was.
        .plugin(tauri_plugin_single_instance::init(|_app, _args, _cwd| {
            eprintln!("WikiHelp is already running; a second launch was ignored");
        }))
        .invoke_handler(tauri::generate_handler![overlay_init])
        .setup(move |app| setup(app, settings, args))
        .run(tauri::generate_context!())
        .expect("error while running WikiHelp");
}
