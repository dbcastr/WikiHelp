//! The settings window, opened from the tray. One at a time: opening it again brings the open
//! one to the front. It is a normal window with a taskbar button while it is open.
//!
//! While it is open, the overlay shows a sample question and answer (see
//! `Overlay::set_preview`); when it closes, the overlay goes back to what it was and any
//! pending settings change is written at once.

use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};

use crate::commands::AppState;
use crate::overlay::preview_sample;

pub const SETTINGS_LABEL: &str = "settings";

/// Two tray clicks in a row open one window.
static OPENING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Opens the settings window, or brings it to the front. Safe to call on the main thread (the
/// tray menu): the work runs on the async runtime.
pub fn open(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let _one = OPENING.lock().await;
        if let Some(window) = app.get_webview_window(SETTINGS_LABEL) {
            let _ = window.unminimize();
            let _ = window.show();
            if let Err(e) = window.set_focus() {
                eprintln!("settings: couldn't bring the window to the front: {e}");
            }
            return;
        }
        match build(&app) {
            Ok(_) => {
                if let Some(state) = app.try_state::<AppState>() {
                    state.overlay.set_preview(Some(preview_sample()));
                }
            }
            Err(e) => eprintln!("settings: couldn't open the window: {e}"),
        }
    });
}

fn build(app: &AppHandle) -> tauri::Result<WebviewWindow> {
    let window =
        WebviewWindowBuilder::new(app, SETTINGS_LABEL, WebviewUrl::App("settings.html".into()))
            .title("WikiHelp Settings")
            .inner_size(780.0, 580.0)
            .min_inner_size(640.0, 460.0)
            .center()
            .resizable(true)
            .focused(true)
            .build()?;
    let handle = app.clone();
    window.on_window_event(move |event| {
        if let WindowEvent::Destroyed = event {
            // This runs on the main thread; overlay work must not (see `commands`).
            let handle = handle.clone();
            tauri::async_runtime::spawn(async move { closed(&handle) });
        }
    });
    Ok(window)
}

/// The window has closed: the overlay goes back to what it was, and settings are written now.
fn closed(app: &AppHandle) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    state.overlay.set_preview(None);
    let prefs = std::sync::Arc::clone(&state.prefs);
    tauri::async_runtime::spawn_blocking(move || prefs.flush());
}
