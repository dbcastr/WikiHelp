//! The overlay window: transparent, undecorated, always on top, click-through, never focused,
//! not in the taskbar or Alt+Tab.
//!
//! **Every change to the overlay window goes through this module.** Do not call Tauri/tao window
//! setters on it anywhere else: `show`/`hide`, `set_always_on_top`, `set_ignore_cursor_events`,
//! `set_focusable`, `set_decorations`, `set_skip_taskbar` and the like all make tao rewrite the
//! window's extended style from its own flags. That drops `WS_EX_TOOLWINDOW` and brings back
//! `WS_EX_APPWINDOW` (taskbar button and Alt+Tab entry), and `show` also activates the window,
//! taking focus from the game. Moving and resizing (`place`) is safe.
//!
//! So the window is shown and hidden with Win32 calls that never activate it, tao's settings are
//! made once in `create`, and every show re-checks the extended style and restores it if
//! something changed it anyway (logged in debug builds).

use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindow,
    WebviewWindowBuilder,
};
use wikihelp_core::OverlaySettings;

use crate::overlay::{self, Rect, Surface, View};

pub const OVERLAY_LABEL: &str = "overlay";
/// Event carrying a `View` to the page.
pub const VIEW_EVENT: &str = "overlay-view";
/// Event carrying new `OverlaySettings` to the page (the settings screen).
pub const STYLE_EVENT: &str = "overlay-style";

pub fn create(app: &AppHandle, settings: &OverlaySettings) -> tauri::Result<WebviewWindow> {
    let window =
        WebviewWindowBuilder::new(app, OVERLAY_LABEL, WebviewUrl::App("index.html".into()))
            .title("WikiHelp")
            .inner_size(f64::from(settings.width), f64::from(settings.max_height))
            .visible(false)
            .decorations(false)
            .transparent(true)
            .shadow(false)
            .resizable(false)
            .always_on_top(true)
            .skip_taskbar(true)
            .focused(false)
            .focusable(false)
            .build()?;
    // Click-through: the mouse goes to whatever is under the overlay.
    window.set_ignore_cursor_events(true)?;
    place(&window, settings)?;
    #[cfg(windows)]
    native::apply_styles(window.hwnd()?.0 as isize);
    Ok(window)
}

/// New overlay settings from the settings screen: restyles the page and moves and sizes the
/// window. Never on the main thread, and never while holding the overlay lock (moving the
/// window waits for the main thread, which may be waiting for that lock in `overlay_init`).
pub fn restyle(app: &AppHandle, settings: &OverlaySettings) {
    if let Err(e) = app.emit_to(OVERLAY_LABEL, STYLE_EVENT, settings) {
        eprintln!("overlay: could not send the new style: {e}");
    }
    if let Some(window) = app.get_webview_window(OVERLAY_LABEL)
        && let Err(e) = place(&window, settings)
    {
        eprintln!("overlay: could not move the window: {e}");
    }
}

/// Moves and sizes the window for `settings` on the primary monitor.
pub fn place(window: &WebviewWindow, settings: &OverlaySettings) -> tauri::Result<()> {
    let monitor = match window.primary_monitor()? {
        Some(m) => m,
        None => match window.current_monitor()? {
            Some(m) => m,
            None => return Ok(()),
        },
    };
    let area = Rect {
        x: monitor.position().x,
        y: monitor.position().y,
        width: monitor.size().width,
        height: monitor.size().height,
    };
    let r = overlay::place(settings, area, monitor.scale_factor());
    window.set_size(PhysicalSize::new(r.width, r.height))?;
    window.set_position(PhysicalPosition::new(r.x, r.y))?;
    Ok(())
}

/// The real overlay window as an `overlay::Surface`.
pub struct WindowSurface {
    app: AppHandle,
    #[cfg(windows)]
    hwnd: isize,
}

impl WindowSurface {
    pub fn new(window: &WebviewWindow) -> tauri::Result<Self> {
        Ok(Self {
            app: window.app_handle().clone(),
            #[cfg(windows)]
            hwnd: window.hwnd()?.0 as isize,
        })
    }
}

impl Surface for WindowSurface {
    fn render(&self, view: &View) {
        if let Err(e) = self.app.emit_to(OVERLAY_LABEL, VIEW_EVENT, view) {
            eprintln!("overlay: could not send view: {e}");
        }
    }

    fn set_visible(&self, visible: bool) {
        // Callers hold the overlay lock, and the main thread takes that lock too (the
        // `overlay_init` command). Window calls made from here could wait on the main thread
        // (`SetWindowLongPtrW` sends WM_STYLECHANGING to the window's thread) and deadlock, so
        // show and hide run on the main thread, which owns the window. Both go through the same
        // queue, so they keep their order.
        #[cfg(windows)]
        {
            let hwnd = self.hwnd;
            if let Err(e) = self
                .app
                .run_on_main_thread(move || native::set_visible(hwnd, visible))
            {
                eprintln!("overlay: could not show or hide the window: {e}");
            }
        }
        #[cfg(not(windows))]
        {
            use tauri::Manager;
            if let Some(w) = self.app.get_webview_window(OVERLAY_LABEL) {
                let _ = if visible { w.show() } else { w.hide() };
            }
        }
    }
}

#[cfg(windows)]
mod native {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongPtrW, HWND_TOPMOST, SW_HIDE, SWP_NOACTIVATE, SWP_NOMOVE,
        SWP_NOSIZE, SWP_SHOWWINDOW, SetWindowLongPtrW, SetWindowPos, ShowWindow, WS_EX_APPWINDOW,
        WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
    };

    /// Shows without activating (restoring the style first and re-asserting topmost), or hides.
    /// Call on the main thread, which owns the window.
    pub fn set_visible(hwnd: isize, visible: bool) {
        if visible && apply_styles(hwnd) && cfg!(debug_assertions) {
            eprintln!("overlay: window style was changed outside window.rs; restored it");
        }
        let hwnd = hwnd as HWND;
        // SAFETY: plain Win32 calls on our own window handle.
        unsafe {
            if visible {
                SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            } else {
                ShowWindow(hwnd, SW_HIDE);
            }
        }
    }

    /// Puts the overlay's extended style right (see `overlay_ex_style`). Returns `true` if it
    /// had to change anything. Call on the main thread: changing the style sends messages to the
    /// window's thread and waits for them.
    pub fn apply_styles(hwnd: isize) -> bool {
        let hwnd = hwnd as HWND;
        // SAFETY: reading and updating the extended style of our own window.
        unsafe {
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            let Some(fixed) = overlay_ex_style(ex) else {
                return false;
            };
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, fixed as isize);
        }
        true
    }

    /// The extended style the overlay needs, starting from `ex`; `None` if `ex` is already right.
    /// - Tool window, without `WS_EX_APPWINDOW` (which tao always sets and which forces a
    ///   taskbar button): no taskbar button, no Alt+Tab entry. tao has no option for this.
    /// - `WS_EX_NOACTIVATE`: never focused (tao sets it for `focusable(false)`).
    /// - Click-through is `WS_EX_LAYERED | WS_EX_TRANSPARENT` (tao sets both for
    ///   `set_ignore_cursor_events`). `WS_EX_TRANSPARENT` is restored if missing; a missing
    ///   `WS_EX_LAYERED` is not added here, because a layered window without layered attributes
    ///   is not drawn at all.
    pub fn overlay_ex_style(ex: u32) -> Option<u32> {
        let mut want = (ex | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE) & !WS_EX_APPWINDOW;
        if want & WS_EX_LAYERED != 0 {
            want |= WS_EX_TRANSPARENT;
        }
        (want != ex).then_some(want)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use windows_sys::Win32::UI::WindowsAndMessaging::{WS_EX_TOPMOST, WS_EX_WINDOWEDGE};

        const GOOD: u32 = WS_EX_TOPMOST
            | WS_EX_TOOLWINDOW
            | WS_EX_NOACTIVATE
            | WS_EX_LAYERED
            | WS_EX_TRANSPARENT
            | WS_EX_WINDOWEDGE;

        #[test]
        fn correct_style_is_left_alone() {
            assert_eq!(overlay_ex_style(GOOD), None);
        }

        #[test]
        fn style_rewritten_by_tao_is_restored() {
            // What tao writes after any style setter: APPWINDOW back, TOOLWINDOW gone.
            let rewritten = (GOOD | WS_EX_APPWINDOW) & !WS_EX_TOOLWINDOW;
            assert_eq!(overlay_ex_style(rewritten), Some(GOOD));
            // Click-through bit lost while still layered.
            assert_eq!(overlay_ex_style(GOOD & !WS_EX_TRANSPARENT), Some(GOOD));
        }

        #[test]
        fn layered_is_never_added() {
            let not_layered = GOOD & !(WS_EX_LAYERED | WS_EX_TRANSPARENT);
            assert_eq!(overlay_ex_style(not_layered), None);
        }
    }
}
