//! First-run setup (PLAN step 17): a window that walks a new user through 1) the Claude key,
//! 2) the optional OpenAI key, 3) the wiki file and its database build, 4) the speech model
//! download. It opens by itself at start while something essential is missing (the Claude key,
//! the wiki database, the selected speech model), can be closed at any step, and opens again at
//! the next start until nothing is missing; meanwhile the tray also offers "Setup…".
//!
//! Setup works on the same data folder as the rest of the app (`--data-dir`, or the app data
//! folder) and saves keys exactly as Settings does.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;
use tauri::{AppHandle, Manager, State, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

use crate::commands::AppState;
use crate::keystore::Provider;
use crate::services::{self, BuildState, KeyStatus, Missing};
use crate::status::Line;
use crate::tray;

pub const SETUP_LABEL: &str = "setup";

/// Where the Terraria wiki explains its offline copy and links the latest Kiwix file.
pub const WIKI_DOWNLOAD_PAGE: &str = "https://terraria.wiki.gg/wiki/Terraria_Wiki:Offline_access";

/// Two tray clicks in a row open one window.
static OPENING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Opens the setup window, or brings it to the front. Safe to call on the main thread: the work
/// runs on the async runtime.
pub fn open(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let _one = OPENING.lock().await;
        if let Some(window) = app.get_webview_window(SETUP_LABEL) {
            let _ = window.unminimize();
            let _ = window.show();
            let _ = window.set_focus();
            return;
        }
        let built =
            WebviewWindowBuilder::new(&app, SETUP_LABEL, WebviewUrl::App("setup.html".into()))
                .title("Set up WikiHelp")
                .inner_size(720.0, 540.0)
                .min_inner_size(600.0, 460.0)
                .center()
                .resizable(true)
                .focused(true)
                .build();
        if let Err(e) = built {
            eprintln!("setup: couldn't open the window: {e}");
        }
    });
}

/// Shows "Setup…" in the tray while something is missing, and hides it once nothing is.
pub fn refresh_tray(app: &AppHandle, missing: Missing) {
    tray::show_setup(app, missing.any());
}

#[derive(Serialize)]
pub struct WikiStep {
    /// The database file the build writes, and the app reads.
    path: Option<String>,
    /// Found, missing, or why it can't be used.
    line: Line,
    build: BuildState,
}

#[derive(Serialize)]
pub struct SpeechStep {
    /// "base.en".
    model: &'static str,
    /// Download size in MB.
    size_mb: u64,
    done: bool,
    /// Loading, downloading (with percent), ready, or what went wrong.
    line: Line,
}

#[derive(Serialize)]
pub struct SetupView {
    missing: Missing,
    keys: Vec<KeyStatus>,
    wiki: WikiStep,
    speech: SpeechStep,
    /// The talk key, as a `KeyboardEvent.code` (for "Hold ` in Terraria …").
    talk_key: String,
    /// `--data-dir`, if given: setup fills that folder.
    data_dir: Option<String>,
}

/// Everything the setup page shows; it polls this while open.
#[tauri::command]
pub async fn setup_status(app: AppHandle, state: State<'_, AppState>) -> Result<SetupView, String> {
    let live = state.live()?;
    let missing = live.missing();
    refresh_tray(&app, missing);
    let paths = live.paths();
    let model = live.whisper_model();
    Ok(SetupView {
        missing,
        keys: Provider::ALL.map(|p| live.key_status(p)).to_vec(),
        wiki: WikiStep {
            path: paths
                .as_ref()
                .ok()
                .map(|p| p.database.display().to_string()),
            line: match &paths {
                Ok(_) => services::database_line(&state.services),
                Err(message) => Line::new(crate::status::Tone::Error, message.clone()),
            },
            build: live.build_state(),
        },
        speech: SpeechStep {
            model: model.name(),
            size_mb: (voice::ModelFile::for_model(model).size + voice::ModelFile::VAD.size)
                .div_ceil(1_000_000),
            done: !missing.speech_model,
            // Without the CPU reason: that needs the GPU check, which only Settings runs.
            line: services::speech_line(&state.services),
        },
        talk_key: state.prefs.get().hotkey,
        data_dir: live.data_dir_flag().map(|d| d.display().to_string()),
    })
}

/// "Get the wiki file": the wiki's offline-access page in the default browser.
#[tauri::command]
pub async fn setup_open_wiki_page(window: WebviewWindow) -> Result<(), String> {
    from_setup(&window)?;
    // On its own short-lived thread, set up for COM as the shell expects.
    std::thread::spawn(|| open_in_browser(WIKI_DOWNLOAD_PAGE))
        .join()
        .map_err(|_| "Internal error while opening the browser.".to_string())?
}

/// The setup commands answer only the setup window.
fn from_setup(window: &WebviewWindow) -> Result<(), String> {
    crate::commands::only_from(window, &[SETUP_LABEL])
}

#[derive(Serialize)]
pub struct ZimChosen {
    /// Why the file can't be used, as `ingest::check_zim` says it.
    error: Option<String>,
    /// "Terraria Wiki, 2026-10-23": the build has started.
    wiki: Option<String>,
}

/// "Choose .zim file": checks the file and starts the database build (progress in
/// `setup_status`). `None` when the picker was cancelled.
#[tauri::command]
pub async fn setup_choose_zim(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Option<ZimChosen>, String> {
    use tauri_plugin_dialog::DialogExt;
    from_setup(&window)?;
    let live = std::sync::Arc::clone(state.live()?);
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_title("Choose the Terraria wiki file")
        .set_parent(&window)
        .add_filter("Kiwix wiki file", &["zim"])
        .pick_file(move |file| {
            let _ = tx.send(file);
        });
    let Some(zim) = rx
        .await
        .map_err(|e| e.to_string())?
        .and_then(|f| f.into_path().ok())
    else {
        return Ok(None);
    };
    let checked = {
        let zim = zim.clone();
        tauri::async_runtime::spawn_blocking(move || ingest::check_zim(&zim))
            .await
            .map_err(|e| e.to_string())?
    };
    Ok(Some(match checked {
        Err(e) => ZimChosen {
            error: Some(e.to_string()),
            wiki: None,
        },
        Ok(info) => {
            live.build_wiki(PathBuf::from(&zim))?;
            ZimChosen {
                error: None,
                wiki: Some(if info.date.is_empty() {
                    info.title
                } else {
                    format!("{}, {}", info.title, info.date)
                }),
            }
        }
    }))
}

#[tauri::command]
pub async fn setup_cancel_build(
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    from_setup(&window)?;
    state.live()?.cancel_build();
    Ok(())
}

/// "Download" for the speech model (progress in `setup_status`).
#[tauri::command]
pub async fn setup_download_model(
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    from_setup(&window)?;
    state.live()?.download_speech_model();
    Ok(())
}

/// "Close" on the last step (or "Skip setup"): closes the setup window.
#[tauri::command]
pub async fn setup_close(window: WebviewWindow) -> Result<(), String> {
    if window.label() == SETUP_LABEL {
        window.close().map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Opens `url` in the default browser. Call on a thread of its own: it sets the thread up for
/// COM (single-threaded apartment), as ShellExecute expects, and tears it down again.
#[cfg(windows)]
fn open_in_browser(url: &str) -> Result<(), String> {
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
    };
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (verb, target) = (wide("open"), wide(url));
    // SAFETY: COM set up on this thread for the call, undone only if it succeeded.
    let com = unsafe {
        CoInitializeEx(
            std::ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        )
    };
    // SAFETY: NUL-terminated strings that outlive the call; no parent window.
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if com >= 0 {
        // SAFETY: pairs the successful CoInitializeEx above, on the same thread.
        unsafe { CoUninitialize() };
    }
    // ShellExecute returns a value above 32 on success.
    if result as usize > 32 {
        Ok(())
    } else {
        Err(format!("Couldn't open the browser. The page is {url}"))
    }
}

#[cfg(not(windows))]
fn open_in_browser(url: &str) -> Result<(), String> {
    Err(format!("Open {url} in your browser."))
}

/// Set once setup has opened by itself this session (it doesn't again until the next start).
static OPENED_AT_START: AtomicBool = AtomicBool::new(false);

/// At start: opens setup if something essential is missing, and puts "Setup…" in the tray.
pub fn at_start(app: &AppHandle, missing: Missing) {
    refresh_tray(app, missing);
    if missing.any() && !OPENED_AT_START.swap(true, Ordering::SeqCst) {
        eprintln!("setup: something is missing ({missing:?}); opening setup");
        open(app);
    }
}
