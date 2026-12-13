//! Tray icon: the app's only presence outside the overlay (and the settings or setup window
//! while one is open). Menu: Setup… (only while first-run setup is incomplete), Settings…,
//! Quit.

use std::sync::Mutex;

use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Wry};

use crate::{settings_window, setup};

const TRAY_ID: &str = "wikihelp";
const SETUP_ID: &str = "setup";
const SETTINGS_ID: &str = "settings";
const QUIT_ID: &str = "quit";

/// Whether the menu has "Setup…" now; `None` before the tray exists.
static SETUP_SHOWN: Mutex<Option<bool>> = Mutex::new(None);

fn menu(app: &AppHandle, with_setup: bool) -> tauri::Result<Menu<Wry>> {
    let setup = MenuItem::with_id(app, SETUP_ID, "Setup…", true, None::<&str>)?;
    let settings = MenuItem::with_id(app, SETTINGS_ID, "Settings…", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, QUIT_ID, "Quit WikiHelp", true, None::<&str>)?;
    let separator = PredefinedMenuItem::separator(app)?;
    if with_setup {
        Menu::with_items(app, &[&setup, &settings, &separator, &quit])
    } else {
        Menu::with_items(app, &[&settings, &separator, &quit])
    }
}

pub fn create(app: &AppHandle) -> tauri::Result<()> {
    let mut tray = TrayIconBuilder::with_id(TRAY_ID)
        .tooltip("WikiHelp")
        .menu(&menu(app, false)?)
        .show_menu_on_left_click(true)
        .on_menu_event(|app, event| match event.id().as_ref() {
            SETUP_ID => setup::open(app),
            SETTINGS_ID => settings_window::open(app),
            QUIT_ID => app.exit(0),
            _ => {}
        });
    if let Some(icon) = tray_icon().or_else(|| app.default_window_icon().cloned()) {
        tray = tray.icon(icon);
    }
    tray.build(app)?;
    *SETUP_SHOWN.lock().unwrap_or_else(|e| e.into_inner()) = Some(false);
    Ok(())
}

/// Adds or removes "Setup…"; does nothing if the menu already is that way.
pub fn show_setup(app: &AppHandle, show: bool) {
    let mut shown = SETUP_SHOWN.lock().unwrap_or_else(|e| e.into_inner());
    if *shown != Some(!show) {
        return; // no tray yet, or already right
    }
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        return;
    };
    match menu(app, show).and_then(|m| tray.set_menu(Some(m))) {
        Ok(()) => *shown = Some(show),
        Err(e) => eprintln!("tray: couldn't update the menu: {e}"),
    }
}

/// The app icon (`icons/icon.ico`, embedded in the exe) at the tray's size. Windows picks the
/// ICO entry made for that size (16, 20, 24 or 32 px with display scaling), which is sharper
/// than the default window icon (32 px) shrunk by the taskbar.
#[cfg(windows)]
fn tray_icon() -> Option<Image<'static>> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSMICON, SM_CYSMICON};
    // SAFETY: GetSystemMetrics has no preconditions; it returns 0 on failure.
    let (w, h) = unsafe { (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON)) };
    let size = |n: i32| u32::try_from(n).ok().filter(|&n| n > 0).unwrap_or(16);
    Image::from_icon_resource(
        tauri::utils::platform::WINDOWS_APP_ICON_RESOURCE_ID,
        size(w),
        size(h),
    )
    .map_err(|e| eprintln!("tray: no app icon resource ({e}); using the window icon"))
    .ok()
}

#[cfg(not(windows))]
fn tray_icon() -> Option<Image<'static>> {
    None
}
