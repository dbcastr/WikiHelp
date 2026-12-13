//! Tray icon: the app's only presence outside the overlay. Menu: Settings (placeholder until
//! step 16) and Quit.

use tauri::AppHandle;
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;

const SETTINGS_ID: &str = "settings";
const QUIT_ID: &str = "quit";

pub fn create(app: &AppHandle) -> tauri::Result<()> {
    // Disabled until the settings screen exists (PLAN step 16).
    let settings = MenuItem::with_id(app, SETTINGS_ID, "Settings…", false, None::<&str>)?;
    let quit = MenuItem::with_id(app, QUIT_ID, "Quit WikiHelp", true, None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[&settings, &PredefinedMenuItem::separator(app)?, &quit],
    )?;

    let mut tray = TrayIconBuilder::with_id("wikihelp")
        .tooltip("WikiHelp")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(|app, event| {
            if event.id() == QUIT_ID {
                app.exit(0);
            }
        });
    if let Some(icon) = tray_icon().or_else(|| app.default_window_icon().cloned()) {
        tray = tray.icon(icon);
    }
    tray.build(app)?;
    Ok(())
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
