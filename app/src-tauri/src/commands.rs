//! The commands behind the settings screen (`app/src/settings.js`) and the overlay page.
//!
//! Every settings command is `async`: Tauri runs those on its async runtime, never on the main
//! thread, so window work they cause (showing or moving the overlay) is posted to the main
//! thread in order rather than run inline (see `window`).
//!
//! The page sends the whole settings object with a growing sequence number on every change; a
//! change that arrives after a newer one is dropped, so the newest state always wins. Each
//! change is applied at once and saved shortly after (see `prefs`). API keys never travel in
//! that object: they have their own commands, and only their masked form comes back.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tauri::{AppHandle, State, WebviewWindow};
use wikihelp_core::{OverlaySettings, Settings, WhisperModel, paths};

use crate::controller::Services;
use crate::holdtap::{self, HoldSetting};
use crate::keys::{self, ScanKey};
use crate::keystore::Provider;
use crate::overlay::{Overlay, View};
use crate::prefs::{self, Changes, Prefs};
use crate::services::{self, KeyCheck, KeyStatus, Live};
use crate::settings_window::SETTINGS_LABEL;
use crate::status::{Line, Tone};
use crate::window::{self, WindowSurface};

pub struct AppState {
    /// The overlay settings in use, for a page that (re)loads.
    pub style: Mutex<OverlaySettings>,
    pub overlay: Arc<Overlay<WindowSurface>>,
    pub prefs: Arc<Prefs>,
    pub services: Arc<Services>,
    /// The real services; `None` with `--demo` (stand-ins that can't be changed).
    pub live: Option<Arc<Live>>,
    pub hold: HoldSetting,
    /// Sequence number of the last settings change applied.
    pub applied: tokio::sync::Mutex<u64>,
}

impl AppState {
    pub fn live(&self) -> Result<&Arc<Live>, String> {
        self.live
            .as_ref()
            .ok_or_else(|| "Not available with --demo.".to_string())
    }
}

/// What the overlay page needs when it loads.
#[derive(Serialize)]
pub struct OverlayInit {
    style: OverlaySettings,
    view: View,
}

/// Set once the overlay page has loaded and asked for its first view.
pub static PAGE_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[tauri::command]
pub fn overlay_init(state: State<'_, AppState>) -> OverlayInit {
    PAGE_READY.store(true, std::sync::atomic::Ordering::Relaxed);
    OverlayInit {
        style: state
            .style
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone(),
        view: state.overlay.view(),
    }
}

/// The run's command-line overrides, which the page mentions.
#[derive(Serialize)]
struct Flags {
    demo: bool,
    /// `--tts` value.
    tts: Option<&'static str>,
    /// `--data-dir` folder.
    data_dir: Option<String>,
}

#[derive(Serialize)]
struct PiperOption {
    name: &'static str,
    description: &'static str,
    installed: bool,
}

#[derive(Serialize)]
struct Limits {
    hold_ms: [u64; 2],
    width: [u32; 2],
    max_height: [u32; 2],
    margin: [i32; 2],
    font_size: [f32; 2],
}

#[derive(Serialize)]
pub struct SettingsView {
    settings: Settings,
    seq: u64,
    flags: Flags,
    limits: Limits,
    /// `KeyboardEvent.code` names that can be the talk key.
    talk_keys: Vec<&'static str>,
    openai_voices: &'static [&'static str],
    piper_voices: Vec<PiperOption>,
    default_piper_voice: &'static str,
    /// Where the database is when none is chosen.
    default_database: Option<String>,
    keys: Vec<KeyStatus>,
}

/// What the page needs when it loads, i.e. when the settings window opens. Also starts a check
/// of any key saved while offline (its mark follows in `settings_status`).
#[tauri::command]
pub async fn settings_get(state: State<'_, AppState>) -> Result<SettingsView, String> {
    if let Some(live) = &state.live {
        live.check_unchecked_keys();
    }
    let seq = *state.applied.lock().await;
    let models = state
        .live
        .as_ref()
        .and_then(|live| live.paths().ok())
        .map(|p| p.models);
    let piper_voices = voice::piper_voices()
        .iter()
        .map(|v| PiperOption {
            name: v.name,
            description: v.description,
            installed: models
                .as_deref()
                .is_some_and(|m| voice::is_piper_installed(m, Some(v.name))),
        })
        .collect();
    Ok(SettingsView {
        settings: state.prefs.get(),
        seq,
        flags: Flags {
            demo: state.live.is_none(),
            tts: state
                .live
                .as_ref()
                .and_then(|l| l.tts_flag())
                .map(|t| t.name()),
            data_dir: state
                .live
                .as_ref()
                .and_then(|l| l.data_dir_flag())
                .map(|d| d.display().to_string()),
        },
        limits: Limits {
            hold_ms: [
                holdtap::MIN_HOLD.as_millis() as u64,
                holdtap::MAX_HOLD.as_millis() as u64,
            ],
            width: [prefs::WIDTH.0, prefs::WIDTH.1],
            max_height: [prefs::MAX_HEIGHT.0, prefs::MAX_HEIGHT.1],
            margin: [prefs::MARGIN.0, prefs::MARGIN.1],
            font_size: [prefs::FONT_SIZE.0, prefs::FONT_SIZE.1],
        },
        talk_keys: keys::codes().collect(),
        openai_voices: voice::tts::voices(),
        piper_voices,
        default_piper_voice: voice::DEFAULT_PIPER_VOICE,
        default_database: paths::app_data_dir()
            .map(|d| d.join(paths::DB_FILE).display().to_string()),
        keys: match &state.live {
            Some(live) => Provider::ALL.map(|p| live.key_status(p)).to_vec(),
            None => Vec::new(),
        },
    })
}

#[derive(Serialize)]
pub struct SetReply {
    settings: Settings,
    seq: u64,
    /// Values refused, with why ("ShiftLeft can't be the talk key.").
    refused: Vec<String>,
}

/// Applies and saves a change. `seq` must be higher than the last change applied, else the
/// change is stale and dropped (the reply carries what is in use).
#[tauri::command]
pub async fn settings_set(
    app: AppHandle,
    state: State<'_, AppState>,
    seq: u64,
    settings: Settings,
) -> Result<SetReply, String> {
    let mut applied = state.applied.lock().await;
    if seq <= *applied {
        return Ok(SetReply {
            settings: state.prefs.get(),
            seq: *applied,
            refused: Vec::new(),
        });
    }
    *applied = seq;
    let old = state.prefs.get();
    let (new, refused) = prefs::sanitize(&old, settings);
    let changes = Changes::between(&old, &new);
    if changes != Changes::default() {
        state.prefs.set(new.clone());
        apply(&app, &state, &new, &changes).await;
    }
    Ok(SetReply {
        settings: new,
        seq,
        refused,
    })
}

/// Puts a change into effect, part by part. Holds the settings lock (`applied`), so changes
/// take effect in the order they were made.
async fn apply(app: &AppHandle, state: &AppState, new: &Settings, changes: &Changes) {
    if changes.overlay {
        *state.style.lock().unwrap_or_else(|e| e.into_inner()) = new.overlay.clone();
        window::restyle(app, &new.overlay);
    }
    if changes.hotkey
        && let Some(key) = ScanKey::from_code(&new.hotkey)
    {
        eprintln!("hotkey: talk key is now {}", new.hotkey);
        #[cfg(windows)]
        crate::hook::set_key(key);
        #[cfg(not(windows))]
        let _ = key;
    }
    if changes.hold {
        let (hold, _) = holdtap::hold_threshold(new.hold_threshold_ms);
        state.hold.set(hold);
    }
    let Some(live) = &state.live else {
        return;
    };
    if changes.voice {
        live.apply_voice(&new.voice);
    }
    if changes.whisper {
        live.apply_whisper(new.whisper.clone());
    }
    if changes.microphone {
        live.apply_microphone(new.microphone.clone()).await;
    }
    if changes.database {
        live.apply_database(new);
    }
}

#[derive(Serialize)]
pub struct StatusView {
    speech: Line,
    database: Line,
    /// The database in use (with `--data-dir`, the one in that folder).
    database_path: Option<String>,
    microphone: Option<Line>,
    voice: Vec<Line>,
    stage: Option<String>,
    /// Why `settings.json` couldn't be written, if it couldn't.
    save_error: Option<String>,
    /// Each key's mark and whether it is being checked (no key, masked or not).
    key_checks: Vec<KeyCheck>,
    /// "GPU transcription crashed last time; using CPU", while the GPU is avoided.
    gpu_crash: Option<&'static str>,
    /// Setup is building the wiki database: the database path stays as it is meanwhile.
    building: bool,
}

/// What the page polls while open: loads, downloads, the stage, key checks.
#[tauri::command]
pub async fn settings_status(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<StatusView, String> {
    // A key saved here may complete first-run setup.
    if let Some(live) = &state.live {
        crate::setup::refresh_tray(&app, live.missing());
    }
    let paths = state.live.as_ref().map(|live| live.paths());
    let stage_file = paths
        .as_ref()
        .and_then(|p| p.as_ref().ok())
        .map(|p| p.stage.clone());
    let (database, database_path) = match &paths {
        None => (Line::new(Tone::Ok, "A stand-in (--demo)."), None),
        Some(Err(message)) => (Line::new(Tone::Error, message.clone()), None),
        Some(Ok(p)) => (
            services::database_line(&state.services),
            Some(p.database.display().to_string()),
        ),
    };
    let services = Arc::clone(&state.services);
    let stage = tauri::async_runtime::spawn_blocking(move || {
        services::stage(&services, stage_file.as_deref()).map(|s| s.label)
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(StatusView {
        speech: match &state.live {
            Some(live) => live.speech_line(),
            None => services::speech_line(&state.services),
        },
        database,
        database_path,
        microphone: state.live.as_ref().map(|l| l.microphone_line()),
        voice: state
            .live
            .as_ref()
            .map(|l| l.voice_notes())
            .unwrap_or_default(),
        stage,
        save_error: state.prefs.error(),
        key_checks: match &state.live {
            Some(live) => Provider::ALL.map(|p| live.key_check(p)).to_vec(),
            None => Vec::new(),
        },
        gpu_crash: state.live.as_ref().and_then(|l| l.gpu_crash_note()),
        building: state.live.as_ref().is_some_and(|l| l.building()),
    })
}

/// "Try GPU again (restarts WikiHelp)" after a GPU crash: forgets it and restarts, because
/// Vulkan can't be turned back on within a process. The new start uses the GPU, guarded.
/// Settings are saved first (the exit handler also flushes them).
#[tauri::command]
pub async fn settings_try_gpu(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    only_from(&window, &[SETTINGS_LABEL])?;
    state.live()?.forget_gpu_crash();
    state.prefs.flush();
    eprintln!("gpu: trying the GPU again; restarting WikiHelp");
    // `restart` never returns; off the main thread it asks the event loop to exit and restarts
    // after the exit handler, once the single-instance lock is released.
    std::thread::spawn(move || app.restart());
    Ok(())
}

#[derive(Serialize)]
pub struct Microphones {
    names: Vec<String>,
    error: Option<String>,
}

/// The microphones to choose from. Off the main thread (cpal sets up COM on the asking thread).
#[tauri::command]
pub async fn settings_microphones() -> Result<Microphones, String> {
    let listed = tauri::async_runtime::spawn_blocking(voice::list_microphones)
        .await
        .map_err(|e| e.to_string())?;
    Ok(match listed {
        Ok(names) => Microphones { names, error: None },
        Err(e) => Microphones {
            names: Vec::new(),
            error: Some(e.to_string()),
        },
    })
}

/// The speech models to offer: `small.en` only with a GPU. Also notes whether Vulkan and a GPU
/// are there, for "why on the CPU". Off the main thread: `gpus()` and `offered_models()` wait
/// for a model load in progress (whisper.cpp's set-up lock).
#[tauri::command]
pub async fn settings_models(state: State<'_, AppState>) -> Result<Vec<WhisperModel>, String> {
    let Some(live) = &state.live else {
        return Ok(vec![WhisperModel::BaseEn]);
    };
    // Listing GPUs may be this process's first Vulkan touch: guarded like a model load.
    // Vulkan off this session (a GPU crash): no driver code, and not even the loader DLL;
    // base.en is all there is, and the crash note says why.
    let disabled = crate::gpu_guard::vulkan_disabled();
    let listing = Arc::clone(live);
    let (models, support) = tauri::async_runtime::spawn_blocking(move || {
        if disabled {
            let support = services::GpuSupport {
                vulkan: true,
                gpus: 0,
            };
            return (voice::offered_models(), support);
        }
        // May be the process's first Vulkan touch: guarded while it runs (`gpu_guard`).
        listing.listing_gpus(|| {
            let support = services::GpuSupport {
                vulkan: voice::vulkan_loader_present(),
                gpus: voice::gpus().len(),
            };
            (voice::offered_models(), support)
        })
    })
    .await
    .map_err(|e| e.to_string())?;
    live.set_gpu_support(support);
    Ok(models)
}

#[derive(Serialize)]
pub struct KeyReply {
    status: KeyStatus,
    message: String,
    tone: Tone,
}

/// Commands that change something answer only the windows they are for (not the overlay).
pub fn only_from(window: &WebviewWindow, labels: &[&str]) -> Result<(), String> {
    if labels.contains(&window.label()) {
        Ok(())
    } else {
        Err(format!(
            "Not available in the \"{}\" window.",
            window.label()
        ))
    }
}

/// The key commands answer only the settings and setup windows.
fn from_settings(window: &WebviewWindow) -> Result<(), String> {
    only_from(window, &[SETTINGS_LABEL, crate::setup::SETUP_LABEL])
}

/// Checks and saves a pasted key (see `keystore::save_key`).
#[tauri::command]
pub async fn key_save(
    window: WebviewWindow,
    state: State<'_, AppState>,
    provider: Provider,
    key: String,
) -> Result<KeyReply, String> {
    from_settings(&window)?;
    let live = state.live()?;
    let (message, tone) = live.save_key(provider, &key).await;
    drop(key);
    Ok(KeyReply {
        status: live.key_status(provider),
        message,
        tone,
    })
}

#[tauri::command]
pub async fn key_remove(
    window: WebviewWindow,
    state: State<'_, AppState>,
    provider: Provider,
) -> Result<KeyReply, String> {
    from_settings(&window)?;
    let live = state.live()?;
    let (message, tone) = match live.remove_key(provider) {
        Ok(()) => ("Key removed".to_string(), Tone::Ok),
        Err(e) => (e, Tone::Error),
    };
    Ok(KeyReply {
        status: live.key_status(provider),
        message,
        tone,
    })
}

/// "Choose file…" for the wiki database. Returns the chosen file, or `None` if cancelled; the
/// page then sets it like any other setting.
#[tauri::command]
pub async fn database_pick(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    use tauri_plugin_dialog::DialogExt;
    let start = state
        .live
        .as_ref()
        .and_then(|l| l.paths().ok())
        .and_then(|p| p.database.parent().map(PathBuf::from))
        .filter(|d| d.is_dir());
    let mut dialog = app
        .dialog()
        .file()
        .set_title("Choose the wiki database")
        .set_parent(&window)
        .add_filter("Wiki database", &["db", "sqlite", "sqlite3"])
        .add_filter("All files", &["*"]);
    if let Some(dir) = start {
        dialog = dialog.set_directory(dir);
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    dialog.pick_file(move |file| {
        let _ = tx.send(file);
    });
    let picked = rx.await.map_err(|e| e.to_string())?;
    Ok(picked
        .and_then(|f| f.into_path().ok())
        .map(|p| p.display().to_string()))
}

/// Forgets the saved stage. Returns the stage now (none).
#[tauri::command]
pub async fn stage_reset(state: State<'_, AppState>) -> Result<Option<String>, String> {
    let stage_file = state
        .live
        .as_ref()
        .and_then(|l| l.paths().ok())
        .map(|p| p.stage);
    let services = Arc::clone(&state.services);
    tauri::async_runtime::spawn_blocking(move || {
        services::reset_stage(&services, stage_file.as_deref())?;
        Ok(services::stage(&services, stage_file.as_deref()).map(|s| s.label))
    })
    .await
    .map_err(|e| e.to_string())?
}
