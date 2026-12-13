//! Global talk key through a low-level keyboard hook (`WH_KEYBOARD_LL`).
//!
//! Why a hook rather than `RegisterHotKey` (what Tauri's global-shortcut plugin uses):
//! - The hook sees both key-down and key-up, with the time the key moved. `RegisterHotKey` only
//!   reports the press; the plugin finds the release by polling `GetAsyncKeyState` every 10 ms.
//! - Returning non-zero from the hook swallows the key-down, every auto-repeat and the key-up, so
//!   the focused window (Terraria) never sees the key at all: no `` ` `` in chat, no key state.
//! - It cannot fail because another program already registered the same key.
//!
//! The key is taken only while the game is the foreground window and no Shift, Ctrl or Alt is
//! held; otherwise it passes through untouched, so `` ` `` types normally in other programs and
//! Shift+`` ` `` still types `~` in the game. (`Scope::AnyWindow`, the dev-only `--any-window`
//! flag, takes it everywhere for testing without the game.)
//!
//! The callback runs on the thread that installed the hook and must return quickly (Windows
//! silently removes hooks that are slow), so it only reads atomics and key states, stamps the
//! event and sends it down a channel. That thread runs at high priority and otherwise only pumps
//! messages, plus:
//! - a foreground listener: when another window comes to the front, it looks up that window's
//!   process name once and sets `GAME_IN_FRONT`, which the callback reads;
//! - a desktop-switch listener: on the lock screen, a UAC prompt or Ctrl+Alt+Del the hook sees
//!   no keys, so a key-up can be lost; the controller is told to forget the press (`Reset`);
//! - a timer that re-checks the foreground window (in case an event was missed) and runs the
//!   watchdog: a key the hook swallows never shows as pressed in `GetAsyncKeyState`, so if the
//!   talk key does and the hook has not been passing it on, the hook missed it (Windows removed
//!   it). The hook is then reinstalled. The same goes for a press we are swallowing whose key
//!   shows as down while the hook sees no keys at all: it is getting past a dead or blind hook.
//!   While a press is swallowed, a key that shows as down with the hook still seeing key events
//!   is left alone: that is a twin with the same virtual key (NumpadEnter while Enter is the
//!   talk key), whose repeats reach the live hook. (Not covered: a twin held still for over
//!   1.5 s after another key stopped its repeats looks like a dead hook; the press is then
//!   dropped and the hook reinstalled, which costs that one question.)
//!
//! A press we swallow whose key-up is lost is dropped, never finished: by the watchdog above, or
//! at the next key-down, which comes too long after the last one to be an auto-repeat. The
//! controller is sent `Reset`, which cancels the recording, so nothing is transcribed or asked.
//!
//! Each press belongs to us or to the focused window, from its first key-down to its key-up (see
//! `decide`). Ownership is decided at key-down: whether the game is in front and no modifier is
//! held then. A focus change or modifier in mid-press doesn't split it. A press that was already
//! down when the hook first saw it (held at startup, or while the hook was missing) is left
//! entirely to the window, so it never gets half a press. If the controller has gone away (its
//! channel is closed), the key is let through again.

use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::SystemInformation::GetTickCount;
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW, SetThreadPriority,
    THREAD_PRIORITY_HIGHEST,
};
use windows_sys::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, MAPVK_VK_TO_VSC_EX, MAPVK_VSC_TO_VK_EX, MapVirtualKeyW, VK_CONTROL, VK_MENU,
    VK_PACKET, VK_SHIFT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, EVENT_SYSTEM_DESKTOPSWITCH, EVENT_SYSTEM_FOREGROUND,
    GetForegroundWindow, GetMessageW, GetWindowThreadProcessId, HC_ACTION, KBDLLHOOKSTRUCT,
    LLKHF_EXTENDED, LLKHF_UP, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, SetTimer,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL,
    WINEVENT_OUTOFCONTEXT, WM_APP, WM_TIMER, WM_USER,
};

use crate::controller::HookEvent;
use crate::keys::ScanKey;

/// Image names of the game's processes, matched against the file name of the foreground
/// window's process (not its path), ignoring case. Vanilla only for now; tModLoader is a later
/// feature.
const GAME_PROCESSES: &[&str] = &["Terraria.exe"];

/// Which windows the talk key is taken in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Only while the game is the foreground window (normal use).
    Game,
    /// In every window: the dev-only `--any-window` flag, for testing without the game.
    AnyWindow,
}

/// Packed scan code of the talk key; 0 means "none" (pass every key through).
static TARGET: AtomicU32 = AtomicU32::new(0);
static EVENTS: OnceLock<Sender<HookEvent>> = OnceLock::new();
/// `Scope::AnyWindow`: take the key whatever window is in front.
static ANY_WINDOW: AtomicBool = AtomicBool::new(false);
/// The game owns the foreground window. Written by the foreground listener and the timer, read
/// by the hook callback; all on the hook thread.
static GAME_IN_FRONT: AtomicBool = AtomicBool::new(false);
/// The foreground window `GAME_IN_FRONT` was worked out for.
static FOREGROUND: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
/// The talk key's key-down was swallowed and its key-up has not been seen yet. A key-up is only
/// swallowed when this is set, so the focused window always gets matching pairs.
static SWALLOWING: AtomicBool = AtomicBool::new(false);
/// The hook let the talk key's key-down through to the window (the game was not in front, a
/// modifier was held, …) and has not seen its key-up yet. The key showing as down in
/// `GetAsyncKeyState` is then expected, not a sign that the hook is gone.
static PASSING: AtomicBool = AtomicBool::new(false);
/// Virtual-key code of the last talk-key event, as translated by the layout of the window that
/// had focus. The watchdog checks this one; the hook thread's own layout may map differently.
static LAST_VK: AtomicU32 = AtomicU32::new(0);
/// `GetTickCount` when the hook last let a talk-key event through to the window (or was
/// installed).
static LAST_PASSED_TICK: AtomicU32 = AtomicU32::new(0);
/// `GetTickCount` when the hook last saw any key event (or was installed): a sign of life.
static LAST_HOOK_TICK: AtomicU32 = AtomicU32::new(0);
/// Event time (`KBDLLHOOKSTRUCT::time`) of the last talk-key event, to tell auto-repeats from a
/// new press.
static LAST_TALK_TIME: AtomicU32 = AtomicU32::new(0);
/// The installed hook, so the watchdog can replace it.
pub(crate) static HOOK: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
/// Id of the hook thread once its message queue exists; 0 before.
static HOOK_THREAD: AtomicU32 = AtomicU32::new(0);
/// Posted to the hook thread by `set_key`; `wParam` is the new key's packed scan code.
const WM_SET_KEY: u32 = WM_APP + 1;

/// How often the timer re-checks the foreground window and the watchdog checks that the hook is
/// still receiving the talk key.
const WATCHDOG_MS: u32 = 250;
/// While a key is held, Windows repeats it at least every 400 ms after a delay of at most 1 s
/// (and once another key interrupts the repeats, they never resume). So a key that is down
/// without the hook having passed it on for this long was not seen at all, and a key-down this
/// long after the previous one is a new press, not a repeat.
const PASSED_RECENTLY_MS: u32 = 1_500;
/// A key event claiming to be older than this has a bogus time; "now" is used instead.
const MAX_EVENT_AGE: Duration = Duration::from_secs(5);

/// Changes the talk key (the settings screen). Takes effect on the next keystroke. A press of
/// the old key that is in progress is dropped: the controller is sent `Reset`, which cancels
/// its recording, and its key-up, no longer the talk key, passes through to the window.
///
/// Once the hook runs, the change is posted to the hook thread and made there between two
/// hook callbacks, so a callback never sees half of it.
pub fn set_key(key: ScanKey) {
    let thread = HOOK_THREAD.load(Ordering::Relaxed);
    // SAFETY: posting a plain message to our own thread's queue; fails harmlessly if it's gone.
    if thread != 0 && unsafe { PostThreadMessageW(thread, WM_SET_KEY, key.0 as usize, 0) } != 0 {
        return;
    }
    // Before the hook thread exists (`install`), or if it no longer takes messages.
    retarget(key);
}

/// Makes `key` the talk key and forgets the press in progress, swallowed or passing. On the
/// hook thread once it runs (see `set_key`).
fn retarget(key: ScanKey) {
    TARGET.store(key.0, Ordering::Relaxed);
    LAST_VK.store(0, Ordering::Relaxed);
    LAST_TALK_TIME.store(0, Ordering::Relaxed);
    SWALLOWING.store(false, Ordering::Relaxed);
    PASSING.store(false, Ordering::Relaxed);
    // As for a new hook (`set_hook`): the new key may well be down right now (it was just
    // pressed in the settings window to choose it). That press went down before it was the
    // talk key, so it is the window's, and its repeats are about to pass through; it is not a
    // key the hook missed.
    // SAFETY: GetTickCount has no preconditions.
    LAST_PASSED_TICK.store(unsafe { GetTickCount() }, Ordering::Relaxed);
    send(HookEvent::Reset);
}

/// Installs the hook on its own thread and returns once it is in place. Presses of `key` that
/// are ours (see `Scope`) are swallowed and sent to `events`; every other key, and the talk key
/// in other windows or with a modifier, passes through untouched.
pub fn install(key: ScanKey, scope: Scope, events: Sender<HookEvent>) -> Result<(), String> {
    ANY_WINDOW.store(scope == Scope::AnyWindow, Ordering::Relaxed);
    EVENTS
        .set(events)
        .map_err(|_| "the keyboard hook is already installed".to_string())?;
    // No hook thread yet: set here (its `Reset` finds no press, so it does nothing).
    set_key(key);

    let (ready_tx, ready_rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("keyboard-hook".into())
        .spawn(move || {
            // Under load a starved hook thread delays every keystroke system-wide, and Windows
            // removes hooks that answer too slowly.
            // SAFETY: plain Win32 calls on the current thread.
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
            // SAFETY: GetForegroundWindow has no preconditions.
            foreground_is(unsafe { GetForegroundWindow() });
            let installed = set_hook();
            let ok = installed.is_ok();
            let _ = ready_tx.send(installed);
            if !ok {
                return;
            }

            // SAFETY: both callbacks match WINEVENTPROC; events arrive through this thread's
            // message loop (out of context), so they never run at the same time as the hook.
            let (switch_hook, foreground_hook) = unsafe {
                (
                    SetWinEventHook(
                        EVENT_SYSTEM_DESKTOPSWITCH,
                        EVENT_SYSTEM_DESKTOPSWITCH,
                        std::ptr::null_mut(),
                        Some(desktop_switched),
                        0,
                        0,
                        WINEVENT_OUTOFCONTEXT,
                    ),
                    SetWinEventHook(
                        EVENT_SYSTEM_FOREGROUND,
                        EVENT_SYSTEM_FOREGROUND,
                        std::ptr::null_mut(),
                        Some(foreground_changed),
                        0,
                        0,
                        WINEVENT_OUTOFCONTEXT,
                    ),
                )
            };
            if switch_hook.is_null() {
                eprintln!("keyboard hook: cannot watch for desktop switches (lock screen, UAC)");
            }
            if foreground_hook.is_null() {
                // The timer below still notices, within WATCHDOG_MS.
                eprintln!("keyboard hook: cannot watch the foreground window; polling it");
            }
            // SAFETY: a thread timer; WM_TIMER arrives in the loop below.
            unsafe { SetTimer(std::ptr::null_mut(), 0, WATCHDOG_MS, None) };

            let mut watchdog = Watchdog::default();
            // SAFETY: MSG is plain data; GetMessageW fills it.
            let mut msg: MSG = unsafe { std::mem::zeroed() };
            // Makes sure this thread has a message queue before `set_key` posts to it.
            // SAFETY: peeks (without removing) a message range nobody sends.
            unsafe {
                PeekMessageW(
                    &mut msg,
                    std::ptr::null_mut(),
                    WM_USER,
                    WM_USER,
                    PM_NOREMOVE,
                )
            };
            // SAFETY: GetCurrentThreadId has no preconditions.
            HOOK_THREAD.store(unsafe { GetCurrentThreadId() }, Ordering::Relaxed);
            while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
                if msg.message == WM_TIMER && msg.hwnd.is_null() {
                    refresh_foreground();
                    watchdog.check();
                    continue;
                }
                if msg.message == WM_SET_KEY && msg.hwnd.is_null() {
                    retarget(ScanKey(msg.wParam as u32));
                    // A missed press of the old key is not one of the new key's.
                    watchdog = Watchdog::default();
                    continue;
                }
                unsafe {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            HOOK_THREAD.store(0, Ordering::Relaxed);
            let hook = HOOK.swap(std::ptr::null_mut(), Ordering::Relaxed);
            unsafe { UnhookWindowsHookEx(hook) };
        })
        .map_err(|e| format!("could not start the keyboard hook thread: {e}"))?;

    ready_rx
        .recv()
        .map_err(|_| "the keyboard hook thread stopped".to_string())?
}

/// Installs the keyboard hook on the current thread, which must pump messages.
fn set_hook() -> Result<(), String> {
    // SAFETY: plain Win32 calls; `hook_proc` matches HOOKPROC.
    let hook = unsafe {
        SetWindowsHookExW(
            WH_KEYBOARD_LL,
            Some(hook_proc),
            GetModuleHandleW(std::ptr::null()),
            0,
        )
    };
    if hook.is_null() {
        return Err(format!(
            "could not install the keyboard hook: {}",
            std::io::Error::last_os_error()
        ));
    }
    HOOK.store(hook, Ordering::Relaxed);
    // A new hook has missed nothing yet: a key that is down now was pressed before it existed
    // (it stays the window's, see `decide`), and its repeats are about to reach the hook.
    // SAFETY: GetTickCount has no preconditions.
    let now = unsafe { GetTickCount() };
    LAST_PASSED_TICK.store(now, Ordering::Relaxed);
    LAST_HOOK_TICK.store(now, Ordering::Relaxed);
    Ok(())
}

/// Sends to the controller; `false` if it is gone.
fn send(event: HookEvent) -> bool {
    EVENTS.get().is_some_and(|tx| tx.send(event).is_ok())
}

unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: GetTickCount has no preconditions.
        LAST_HOOK_TICK.store(unsafe { GetTickCount() }, Ordering::Relaxed);
        // SAFETY: for WH_KEYBOARD_LL with HC_ACTION, lparam points to a KBDLLHOOKSTRUCT.
        let kb = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        let target = TARGET.load(Ordering::Relaxed);
        if target != 0 && event_key(kb) == Some(ScanKey(target)) && on_talk_key(kb) {
            // Swallow: the key never reaches the focused window.
            return 1;
        }
    }
    // SAFETY: forwarding the arguments we were given.
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
}

/// Handles a talk-key event; returns whether to swallow it. Constant time: atomics and key
/// states only.
fn on_talk_key(kb: &KBDLLHOOKSTRUCT) -> bool {
    LAST_VK.store(kb.vkCode, Ordering::Relaxed);
    let down = kb.flags & LLKHF_UP == 0;
    let ms_since_last = kb
        .time
        .wrapping_sub(LAST_TALK_TIME.swap(kb.time, Ordering::Relaxed));
    let mut swallowing = SWALLOWING.load(Ordering::Relaxed);
    let swallow = decide(
        down,
        &mut swallowing,
        ms_since_last,
        // Inside the hook this is the state from before this event.
        || is_down(kb.vkCode as u16),
        // Is a new press ours? Decided once, at its key-down.
        || {
            takes_new_press(
                ANY_WINDOW.load(Ordering::Relaxed),
                GAME_IN_FRONT.load(Ordering::Relaxed),
                // SAFETY: GetForegroundWindow has no preconditions.
                || unsafe { GetForegroundWindow() },
                FOREGROUND.load(Ordering::Relaxed),
                || [VK_SHIFT, VK_CONTROL, VK_MENU].into_iter().any(is_down),
            )
        },
        // The key-up of the press we took was lost: the controller cancels that recording.
        || {
            send(HookEvent::Reset);
        },
        || {
            // SAFETY: GetTickCount has no preconditions.
            let at = event_instant(Instant::now(), unsafe { GetTickCount() }, kb.time);
            let delivered = send(HookEvent::Key { down, at });
            if !delivered {
                // Nobody is listening any more: stop taking the key.
                TARGET.store(0, Ordering::Relaxed);
            }
            delivered
        },
    );
    SWALLOWING.store(swallowing, Ordering::Relaxed);
    // The talk key is a single physical key, so a press we take means none is passing.
    PASSING.store(down && !swallow, Ordering::Relaxed);
    if !swallow {
        // SAFETY: GetTickCount has no preconditions.
        LAST_PASSED_TICK.store(unsafe { GetTickCount() }, Ordering::Relaxed);
    }
    swallow
}

/// Whether `vk` is down. Inside the hook callback: before the event being handled.
fn is_down(vk: u16) -> bool {
    // SAFETY: GetAsyncKeyState has no preconditions.
    unsafe { GetAsyncKeyState(i32::from(vk)) < 0 }
}

/// Whether a new press of the talk key is ours: the game is in front (or `any_window`), and no
/// modifier is held. `game_in_front` was worked out for the window `foreground_known`; if
/// another window is in front by now (the foreground listener hasn't caught up, e.g. a key
/// pressed right after Alt+Tab), it is stale and the press passes through.
fn takes_new_press(
    any_window: bool,
    game_in_front: bool,
    foreground_now: impl FnOnce() -> HWND,
    foreground_known: HWND,
    modifier_held: impl FnOnce() -> bool,
) -> bool {
    let in_scope = any_window || (game_in_front && foreground_now() == foreground_known);
    in_scope && !modifier_held()
}

/// Decides one talk-key event: whether to swallow it, updating `swallowing` (we took this
/// press's key-down). `ms_since_last` is the time since the previous talk-key event, by event
/// time. `already_down` tells whether the key was down before this event, which for a key we
/// swallow is never the case; `ours` tells whether a new press is ours to take (see
/// `takes_new_press`), asked only at a new press's key-down; `forget` tells the controller to
/// drop (cancel) the press we were swallowing; `deliver` sends the event to the controller and
/// reports whether it got there. Each press belongs either to us or to the window, from its
/// first key-down to its key-up, so the window never sees half a press, whatever happens to the
/// focus or the modifiers in between.
fn decide(
    down: bool,
    swallowing: &mut bool,
    ms_since_last: u32,
    already_down: impl FnOnce() -> bool,
    ours: impl FnOnce() -> bool,
    forget: impl FnOnce(),
    deliver: impl FnOnce() -> bool,
) -> bool {
    if *swallowing && down && ms_since_last > PASSED_RECENTLY_MS {
        // Too long after the last event of the press we took to be one of its auto-repeats:
        // a new press, so that press's key-up was lost (an elevated window had focus, or the
        // hook was gone for a moment). Cancel it, and decide this press afresh.
        forget();
        *swallowing = false;
    }
    if *swallowing {
        // Auto-repeat or key-up of a press we took.
        let delivered = deliver();
        if down {
            *swallowing = delivered;
            return delivered;
        }
        // We swallowed its key-down, so the key-up too.
        *swallowing = false;
        return true;
    }
    if !down || already_down() {
        // The key-up, or an auto-repeat, of a press the window got (it was not ours at its
        // key-down, the key was held when the app started, or the hook was missing when it went
        // down): it stays the window's.
        return false;
    }
    if !ours() {
        // A new press for the window: another program is in front, or Shift/Ctrl/Alt is held.
        return false;
    }
    // A new press of ours.
    *swallowing = deliver();
    *swallowing
}

fn event_key(kb: &KBDLLHOOKSTRUCT) -> Option<ScanKey> {
    key_of(
        kb.vkCode,
        kb.scanCode,
        kb.flags & LLKHF_EXTENDED != 0,
        // SAFETY: pure lookup in the active keyboard layout.
        |vk| unsafe { MapVirtualKeyW(vk, MAPVK_VK_TO_VSC_EX) },
    )
}

/// The physical key of a hook event. `vk_to_scan` maps a virtual key to a packed scan code
/// (`MapVirtualKeyW(.., MAPVK_VK_TO_VSC_EX)`).
fn key_of(vk: u32, scan: u32, extended: bool, vk_to_scan: impl Fn(u32) -> u32) -> Option<ScanKey> {
    if vk == u32::from(VK_PACKET) {
        // Text typed with SendInput(KEYEVENTF_UNICODE): `scan` holds a UTF-16 character
        // (')' is 0x29, like the backquote's scan code), not a key.
        return None;
    }
    Some(if scan != 0 {
        ScanKey::from_parts(scan, extended)
    } else {
        // Some injected events carry only a virtual-key code.
        let packed = vk_to_scan(vk);
        ScanKey::from_parts(packed & 0xFF, packed & 0xFF00 == 0xE000)
    })
}

/// When a key event happened, from its `time` (the `GetTickCount` millisecond clock, wrapping
/// every 49.7 days), measured back from `now` / `now_tick` read together when the hook runs.
/// Measuring back from the present keeps the wrap harmless: only the age is used.
fn event_instant(now: Instant, now_tick: u32, event_tick: u32) -> Instant {
    let age = Duration::from_millis(u64::from(now_tick.wrapping_sub(event_tick)));
    if age > MAX_EVENT_AGE {
        // A time in the future (wraps to a huge age) or nonsense.
        return now;
    }
    now.checked_sub(age).unwrap_or(now)
}

unsafe extern "system" fn desktop_switched(
    _hook: HWINEVENTHOOK,
    _event: u32,
    _hwnd: HWND,
    _object: i32,
    _child: i32,
    _thread: u32,
    _time: u32,
) {
    // The key-up of a press in progress will happen on the other desktop, unseen.
    SWALLOWING.store(false, Ordering::Relaxed);
    PASSING.store(false, Ordering::Relaxed);
    send(HookEvent::Reset);
}

unsafe extern "system" fn foreground_changed(
    _hook: HWINEVENTHOOK,
    _event: u32,
    _hwnd: HWND,
    _object: i32,
    _child: i32,
    _thread: u32,
    _time: u32,
) {
    // The event arrives a little after the change; ask for the window in front now rather than
    // trust the one it names, which may have lost the foreground again since.
    // SAFETY: GetForegroundWindow has no preconditions.
    foreground_is(unsafe { GetForegroundWindow() });
}

/// Timer backup for `foreground_changed`: catches a change whose event was missed. Looks the
/// process up again only if the foreground window changed.
fn refresh_foreground() {
    // SAFETY: GetForegroundWindow has no preconditions.
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd != FOREGROUND.load(Ordering::Relaxed) {
        foreground_is(hwnd);
    }
}

/// Records that `hwnd` is the foreground window and whether it belongs to the game. Runs on the
/// hook thread, outside the hook callback: it opens the window's process to read its name.
fn foreground_is(hwnd: HWND) {
    FOREGROUND.store(hwnd, Ordering::Relaxed);
    let game = !hwnd.is_null() && process_image(hwnd).is_some_and(|path| is_game(&path));
    let was = GAME_IN_FRONT.swap(game, Ordering::Relaxed);
    if game != was && cfg!(debug_assertions) {
        eprintln!(
            "hotkey: game {}",
            if game { "in front" } else { "not in front" }
        );
    }
}

/// Full path of the executable of the process that owns `hwnd`. `None` if it can't be read
/// (e.g. a protected process), which counts as "not the game".
fn process_image(hwnd: HWND) -> Option<String> {
    let mut pid = 0u32;
    // SAFETY: `hwnd` may be stale; the call then fails and leaves `pid` at 0.
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    if pid == 0 {
        return None;
    }
    // SAFETY: plain Win32 calls; the handle is closed before returning.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut buf = [0u16; 2048];
        let mut len = buf.len() as u32;
        let ok =
            QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len);
        CloseHandle(process);
        (ok != 0).then(|| String::from_utf16_lossy(&buf[..len as usize]))
    }
}

/// Whether an executable path is the game's: its file name, ignoring case, is in
/// `GAME_PROCESSES`.
fn is_game(image_path: &str) -> bool {
    let name = image_path.rsplit(['\\', '/']).next().unwrap_or(image_path);
    GAME_PROCESSES
        .iter()
        .any(|game| name.eq_ignore_ascii_case(game))
}

#[derive(Default)]
struct Watchdog {
    /// The hook was replaced for the press that is still down; don't replace it again until
    /// the key has come up.
    waiting_for_release: bool,
}

impl Watchdog {
    fn check(&mut self) {
        let target = TARGET.load(Ordering::Relaxed);
        if target == 0 {
            return;
        }
        let vk = match LAST_VK.load(Ordering::Relaxed) {
            // Before the first talk-key event: best guess from this thread's layout.
            // SAFETY: pure lookup.
            0 => unsafe { MapVirtualKeyW(target, MAPVK_VSC_TO_VK_EX) },
            vk => vk,
        };
        if vk == 0 {
            return;
        }
        // SAFETY: GetTickCount has no preconditions.
        let now = unsafe { GetTickCount() };
        let seen = Seen {
            async_down: is_down(vk as u16),
            swallowing: SWALLOWING.load(Ordering::Relaxed),
            passing: PASSING.load(Ordering::Relaxed),
            ms_since_passed: now.wrapping_sub(LAST_PASSED_TICK.load(Ordering::Relaxed)),
            ms_since_hook_event: now.wrapping_sub(LAST_HOOK_TICK.load(Ordering::Relaxed)),
        };
        match verdict(seen, &mut self.waiting_for_release) {
            Verdict::Fine => return,
            Verdict::PressEnded => {
                // Nothing to undo: the press was the window's, and its key-up reached it.
                PASSING.store(false, Ordering::Relaxed);
                return;
            }
            Verdict::Missed => {}
        }
        // Windows removed the hook (it does that silently after a timeout), or an elevated
        // window has focus. Reinstalling is harmless either way. The press that got past stays
        // the window's: `decide` lets its repeats and key-up through. A press we were
        // swallowing is dropped: `Reset` cancels its recording, it is never finished or asked.
        eprintln!("keyboard hook: the talk key got past the hook; reinstalling it");
        let old = HOOK.swap(std::ptr::null_mut(), Ordering::Relaxed);
        if !old.is_null() {
            // SAFETY: our own hook handle (fails harmlessly if Windows already removed it).
            unsafe { UnhookWindowsHookEx(old) };
        }
        SWALLOWING.store(false, Ordering::Relaxed);
        PASSING.store(false, Ordering::Relaxed);
        match set_hook() {
            Ok(()) => send(HookEvent::Reset),
            Err(e) => send(HookEvent::Failed(format!(
                "The talk key stopped working: {e}"
            ))),
        };
    }
}

/// What the watchdog reads on each check.
#[derive(Debug, Clone, Copy)]
struct Seen {
    /// The talk key shows as pressed in `GetAsyncKeyState`, which never happens for a press the
    /// hook swallows.
    async_down: bool,
    /// The hook is swallowing a press of the talk key (`SWALLOWING`).
    swallowing: bool,
    /// The hook let a press through and hasn't seen its key-up (`PASSING`).
    passing: bool,
    /// Since the hook last let a talk-key event through, or was installed.
    ms_since_passed: u32,
    /// Since the hook last saw any key event, or was installed.
    ms_since_hook_event: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Fine,
    /// The key is down but the hook never saw it go down, or a press we swallowed is getting
    /// past the hook: Windows removed the hook, or it is blind to the focused window. Drop the
    /// press we were swallowing (cancelled, never asked) and reinstall.
    Missed,
    /// The hook let a press through but didn't see it come up (the key is up now): forget it.
    PressEnded,
}

/// Watchdog decision. `waiting_for_release` limits `Missed` to one verdict per press.
fn verdict(seen: Seen, waiting_for_release: &mut bool) -> Verdict {
    if !seen.async_down {
        *waiting_for_release = false;
    }
    if seen.swallowing {
        // Our press never shows as down. A key that does is either a twin with the same virtual
        // key (NumpadEnter while Enter is the talk key), whose repeats still go through the
        // live hook, or our own key getting past a hook that is gone or blind (an elevated
        // window took focus mid-press): then the hook sees nothing at all, and the key-up we
        // wait for will never come.
        if seen.async_down && seen.ms_since_hook_event > PASSED_RECENTLY_MS && !*waiting_for_release
        {
            *waiting_for_release = true;
            return Verdict::Missed;
        }
        return Verdict::Fine;
    }
    if seen.passing {
        // The hook saw this press go down: it is alive, and a key held this way (in another
        // window, or with a modifier) is expected to show as down, repeating or not.
        // `ms_since_passed` covers the instant between the hook letting the key-down through and
        // Windows marking the key as down.
        return if seen.async_down || seen.ms_since_passed <= WATCHDOG_MS {
            Verdict::Fine
        } else {
            Verdict::PressEnded
        };
    }
    if !seen.async_down || *waiting_for_release || seen.ms_since_passed <= PASSED_RECENTLY_MS {
        return Verdict::Fine;
    }
    *waiting_for_release = true;
    Verdict::Missed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::BACKQUOTE;

    /// One talk-key event for `simulate`.
    #[derive(Clone, Copy)]
    struct Ev {
        down: bool,
        /// The key was already down before the event.
        already_down: bool,
        /// A new press would be ours (game in front, no modifier held).
        ours: bool,
        /// Milliseconds since the previous talk-key event (event time).
        gap: u32,
    }

    /// Our own press: the game is in front, and a swallowed key never shows as already down.
    /// Events follow each other like auto-repeats (Windows' fastest rate).
    const OURS_DOWN: Ev = Ev {
        down: true,
        already_down: false,
        ours: true,
        gap: 33,
    };
    const UP: Ev = Ev {
        down: false,
        already_down: false,
        ours: true,
        gap: 33,
    };

    /// What `decide` did over a run of events.
    #[derive(Debug, Default)]
    struct Run {
        swallowed: Vec<bool>,
        /// Key events that reached the controller (`true` = down); `None` marks a `Reset`.
        sent: Vec<Option<bool>>,
        /// How often a new press's ownership was asked.
        asked: usize,
    }

    fn simulate_run(swallowing: &mut bool, events: &[Ev]) -> Run {
        let mut run = Run::default();
        let sent = std::cell::RefCell::new(Vec::new());
        for ev in events {
            let swallow = decide(
                ev.down,
                swallowing,
                ev.gap,
                || ev.already_down,
                || {
                    run.asked += 1;
                    ev.ours
                },
                || sent.borrow_mut().push(None),
                || {
                    sent.borrow_mut().push(Some(ev.down));
                    true
                },
            );
            run.swallowed.push(swallow);
        }
        run.sent = sent.into_inner();
        run
    }

    /// Runs `decide` over `events` and returns what was swallowed, what reached the controller,
    /// and how often a new press's ownership was asked. No press is forgotten.
    fn simulate(swallowing: &mut bool, events: &[Ev]) -> (Vec<bool>, Vec<bool>, usize) {
        let run = simulate_run(swallowing, events);
        let delivered = run
            .sent
            .iter()
            .map(|s| s.expect("no press is forgotten here"))
            .collect();
        (run.swallowed, delivered, run.asked)
    }

    #[test]
    fn our_press_is_swallowed_whole() {
        let mut s = false;
        // down, two auto-repeats, up.
        let events = [OURS_DOWN, OURS_DOWN, OURS_DOWN, UP];
        let (swallowed, delivered, asked) = simulate(&mut s, &events);
        assert_eq!(swallowed, [true; 4]);
        assert_eq!(delivered, [true, true, true, false]);
        assert_eq!(asked, 1, "decided once, at key-down");
        assert!(!s);
    }

    #[test]
    fn a_press_that_is_not_ours_passes_whole() {
        // Another program in front, or Shift/Ctrl/Alt held at key-down: the key-down passes, so
        // its repeats find the key already down, and the key-up passes too. Nothing is sent.
        let mut s = false;
        let not_ours = Ev {
            ours: false,
            ..OURS_DOWN
        };
        let repeat = Ev {
            already_down: true,
            ..not_ours
        };
        let (swallowed, delivered, asked) = simulate(&mut s, &[not_ours, repeat, repeat, UP]);
        assert_eq!(swallowed, [false; 4]);
        assert!(delivered.is_empty());
        assert_eq!(asked, 1);
        assert!(!s);

        // The next press, with the game in front again, is ours.
        let (swallowed, delivered, _) = simulate(&mut s, &[OURS_DOWN, UP]);
        assert_eq!(swallowed, [true, true]);
        assert_eq!(delivered, [true, false]);
    }

    #[test]
    fn a_focus_or_modifier_change_mid_press_does_not_split_it() {
        // Ours at key-down; then the user alt-tabs away (or presses Shift) while holding the key:
        // the rest of the press is still ours, so the other window never gets a lone key-up.
        let mut s = false;
        let later = Ev {
            ours: false,
            ..OURS_DOWN
        };
        let (swallowed, delivered, asked) = simulate(
            &mut s,
            &[
                OURS_DOWN,
                later,
                Ev {
                    down: false,
                    ..later
                },
            ],
        );
        assert_eq!(swallowed, [true; 3]);
        assert_eq!(delivered, [true, true, false]);
        assert_eq!(asked, 1);

        // The other way round: the window's at key-down, then the game comes to the front
        // while the key is held. The repeats and key-up stay the window's; nothing records.
        let mut s = false;
        let first = Ev {
            ours: false,
            ..OURS_DOWN
        };
        let repeat_in_game = Ev {
            already_down: true,
            ..OURS_DOWN
        };
        let (swallowed, delivered, asked) =
            simulate(&mut s, &[first, repeat_in_game, repeat_in_game, UP]);
        assert_eq!(swallowed, [false; 4]);
        assert!(delivered.is_empty());
        assert_eq!(asked, 1);
    }

    #[test]
    fn a_press_the_window_got_stays_the_windows() {
        // Key held when the app started, or the hook was reinstalled during a hold: the
        // repeats find the key already down. Nothing is swallowed or sent, so the game gets its
        // key-up and nothing records.
        let mut s = false;
        let held = Ev {
            already_down: true,
            ..OURS_DOWN
        };
        let (swallowed, delivered, asked) = simulate(&mut s, &[held, held, UP]);
        assert_eq!(swallowed, [false; 3]);
        assert!(delivered.is_empty());
        assert_eq!(asked, 0);
        assert!(!s);

        // The next press is ours again.
        let (swallowed, delivered, _) = simulate(&mut s, &[OURS_DOWN, UP]);
        assert_eq!(swallowed, [true, true]);
        assert_eq!(delivered, [true, false]);
    }

    #[test]
    fn stray_key_up_passes() {
        let mut s = false;
        let (swallowed, delivered, asked) = simulate(&mut s, &[UP]);
        assert_eq!(swallowed, [false]);
        assert!(delivered.is_empty());
        assert_eq!(asked, 0);
    }

    #[test]
    fn undeliverable_press_passes_whole() {
        let mut s = false;
        let deliver_fails = || false;
        let ours = || true;
        let keep = || panic!("nothing to forget");
        assert!(!decide(
            true,
            &mut s,
            33,
            || false,
            ours,
            keep,
            deliver_fails
        ));
        assert!(!s);
        // Its key-up passes too (and is not sent).
        assert!(!decide(
            false,
            &mut s,
            33,
            || false,
            ours,
            keep,
            || panic!("not sent")
        ));

        // Controller gone in the middle of our press: the key-up we still owe is swallowed.
        let mut s = true;
        assert!(
            !decide(true, &mut s, 33, || false, ours, keep, deliver_fails),
            "repeat passes"
        );
        assert!(!s);
        let mut s = true;
        assert!(
            decide(false, &mut s, 33, || false, ours, keep, deliver_fails),
            "key-up of ours"
        );
        assert!(!s);
    }

    #[test]
    fn a_lost_key_up_is_noticed_at_the_next_press_which_is_decided_afresh() {
        // Our press's key-up was lost (an elevated window had focus). The next key-down comes
        // far too late to be an auto-repeat: the old press is dropped (a `Reset`, so its
        // recording is cancelled, never asked), and the new press is judged on its own. Outside
        // the game it passes whole instead of being swallowed as part of the old press.
        let mut s = false;
        let next_outside_game = Ev {
            ours: false,
            gap: 10_000,
            ..OURS_DOWN
        };
        let repeat = Ev {
            already_down: true,
            ..next_outside_game
        };
        let run = simulate_run(&mut s, &[OURS_DOWN, next_outside_game, repeat, UP]);
        assert_eq!(run.swallowed, [true, false, false, false]);
        assert_eq!(run.sent, [Some(true), None]);
        assert!(!s);

        // In the game, the late key-down starts a fresh press of ours.
        let mut s = false;
        let next_in_game = Ev {
            gap: PASSED_RECENTLY_MS + 1,
            ..OURS_DOWN
        };
        let run = simulate_run(&mut s, &[OURS_DOWN, next_in_game, UP]);
        assert_eq!(run.swallowed, [true; 3]);
        assert_eq!(run.sent, [Some(true), None, Some(true), Some(false)]);
        assert_eq!(run.asked, 2);
    }

    #[test]
    fn a_long_hold_without_repeats_is_not_a_lost_key_up() {
        // Holding the talk key while pressing another key stops its repeats for good; its key-up
        // may come much later, and a repeat-rate gap (up to the 1 s delay) is normal too.
        let mut s = false;
        let late_up = Ev { gap: 20_000, ..UP };
        let first_repeat = Ev {
            gap: 1_000,
            ..OURS_DOWN
        };
        let run = simulate_run(&mut s, &[OURS_DOWN, first_repeat, late_up]);
        assert_eq!(run.swallowed, [true; 3]);
        assert_eq!(run.sent, [Some(true), Some(true), Some(false)]);
    }

    #[test]
    fn a_new_press_is_ours_only_with_the_game_really_in_front_and_no_modifier() {
        let game: HWND = 0x10 as HWND;
        let other: HWND = 0x20 as HWND;
        let no_modifier = || false;
        assert!(takes_new_press(false, true, || game, game, no_modifier));
        // Just alt-tabbed away: the listener hasn't caught up yet, but the window in front is no
        // longer the one `game_in_front` was worked out for.
        assert!(!takes_new_press(false, true, || other, game, no_modifier));
        assert!(!takes_new_press(false, false, || game, game, no_modifier));
        assert!(!takes_new_press(false, true, || game, game, || true));
        // `--any-window` doesn't look at the foreground at all.
        let unused = || -> HWND { panic!("not asked") };
        assert!(takes_new_press(true, false, unused, game, no_modifier));
        assert!(!takes_new_press(true, false, unused, game, || true));
    }

    #[test]
    fn the_game_is_matched_by_file_name_ignoring_case() {
        for path in [
            r"C:\Program Files (x86)\Steam\steamapps\common\Terraria\Terraria.exe",
            r"D:\Games\Terraria\TERRARIA.EXE",
            "Terraria.exe",
        ] {
            assert!(is_game(path), "{path}");
        }
        for path in [
            r"C:\Windows\System32\notepad.exe",
            r"C:\Games\Terraria\TerrariaServer.exe",
            r"C:\Steam\steamapps\common\tModLoader\tModLoader.exe",
            r"C:\Terraria.exe\notepad.exe",
            r"C:\Games\Terraria.exe.bak",
            "",
        ] {
            assert!(!is_game(path), "{path}");
        }
    }

    /// A key that is up, with the hook idle and having let nothing through for a long while.
    const IDLE: Seen = Seen {
        async_down: false,
        swallowing: false,
        passing: false,
        ms_since_passed: 10_000,
        ms_since_hook_event: 10_000,
    };

    #[test]
    fn watchdog_reports_a_missed_key_once_per_press() {
        let mut waiting = false;
        let down = Seen {
            async_down: true,
            ..IDLE
        };
        // Key up: nothing to say.
        assert_eq!(verdict(IDLE, &mut waiting), Verdict::Fine);
        // Down, and the hook has not seen it: missed.
        assert_eq!(verdict(down, &mut waiting), Verdict::Missed);
        // Still held: not reported again.
        assert_eq!(verdict(down, &mut waiting), Verdict::Fine);
        // Released, then missed again: reported again.
        assert_eq!(verdict(IDLE, &mut waiting), Verdict::Fine);
        assert_eq!(verdict(down, &mut waiting), Verdict::Missed);
    }

    #[test]
    fn watchdog_ignores_a_window_press_that_started_before_the_hook_while_its_repeats_flow() {
        let mut waiting = false;
        let at = |ms| Seen {
            async_down: true,
            ms_since_passed: ms,
            ..IDLE
        };
        assert_eq!(verdict(at(0), &mut waiting), Verdict::Fine);
        assert_eq!(verdict(at(PASSED_RECENTLY_MS), &mut waiting), Verdict::Fine);
        // Repeats stopped arriving although the key is down: the hook died mid-press.
        assert_eq!(
            verdict(at(PASSED_RECENTLY_MS + 1), &mut waiting),
            Verdict::Missed
        );
    }

    #[test]
    fn watchdog_never_fires_while_the_key_legitimately_passes_through() {
        // ` held in another program (or with Shift) while other keys are typed, so its repeats
        // stop: the hook saw its key-down, so a long hold without repeats is fine.
        let mut waiting = false;
        for ms in [0, 250, PASSED_RECENTLY_MS + 1, 60_000] {
            let held = Seen {
                async_down: true,
                passing: true,
                ms_since_passed: ms,
                ..IDLE
            };
            assert_eq!(verdict(held, &mut waiting), Verdict::Fine, "{ms} ms");
        }
        // The instant between the hook letting the key-down through and Windows marking the key
        // as down.
        let racing = Seen {
            passing: true,
            ms_since_passed: 0,
            ..IDLE
        };
        assert_eq!(verdict(racing, &mut waiting), Verdict::Fine);
        assert!(!waiting);
    }

    #[test]
    fn watchdog_forgets_a_passed_press_whose_key_up_it_missed() {
        // The key is up, but the hook never saw the key-up of the press it let through: forget
        // that press, so the next missed key-down is caught again.
        let mut waiting = false;
        let ended = Seen {
            passing: true,
            ms_since_passed: WATCHDOG_MS + 1,
            ..IDLE
        };
        assert_eq!(verdict(ended, &mut waiting), Verdict::PressEnded);
    }

    #[test]
    fn watchdog_leaves_a_swallowed_press_alone_while_the_hook_is_alive() {
        // Enter is the talk key and held (swallowed); NumpadEnter, its twin, shows VK_RETURN as
        // down, and its repeats go through the live hook. That is not a missed key.
        let mut waiting = false;
        for ms in [0, 33, 400, PASSED_RECENTLY_MS] {
            let twin = Seen {
                async_down: true,
                swallowing: true,
                ms_since_hook_event: ms,
                ..IDLE
            };
            assert_eq!(verdict(twin, &mut waiting), Verdict::Fine, "{ms} ms");
        }
        // A swallowed press held for a long time with no key events at all (its repeats were
        // stopped by another key) never shows as down: fine however long it lasts.
        let held_quietly = Seen {
            swallowing: true,
            ..IDLE
        };
        assert_eq!(verdict(held_quietly, &mut waiting), Verdict::Fine);
        assert!(!waiting);
    }

    #[test]
    fn watchdog_drops_a_swallowed_press_that_gets_past_a_dead_or_blind_hook() {
        // The hook vanished (or an elevated window took focus) mid-hold: the key's repeats now
        // reach the window, so it shows as down, and the hook sees nothing. Its key-up will
        // never reach us, so the press is dropped (reset and cancelled) and the hook reinstalled:
        // once per press.
        let mut waiting = false;
        let past = Seen {
            async_down: true,
            swallowing: true,
            ms_since_hook_event: PASSED_RECENTLY_MS + 1,
            ..IDLE
        };
        assert_eq!(verdict(past, &mut waiting), Verdict::Missed);
        assert!(waiting);
        // After the reinstall the same press, still held, belongs to the window.
        let still_held = Seen {
            async_down: true,
            ms_since_passed: PASSED_RECENTLY_MS + 1,
            ..IDLE
        };
        assert_eq!(verdict(still_held, &mut waiting), Verdict::Fine);
        assert_eq!(verdict(IDLE, &mut waiting), Verdict::Fine);
        assert!(!waiting);
    }

    #[test]
    fn watchdog_leaves_a_twin_key_alone_through_a_whole_hold() {
        // Step 16 carry-over: no false reinstall while a press is swallowed. Enter is the talk
        // key and held (swallowed, never shown as down). At 400 ms NumpadEnter, its twin, goes
        // down: VK_RETURN shows as down. Its first repeat comes after the keyboard delay (up to
        // 1 s), then every 33 ms, all through the live hook. Checks run every 250 ms.
        let mut waiting = false;
        let twin_down_at = 400;
        let first_repeat = twin_down_at + 1_000;
        for now in (0..6_000).step_by(WATCHDOG_MS as usize) {
            let twin_down = now >= twin_down_at;
            let last_hook_event = if now < first_repeat {
                // Enter's own key-down at 0, then the twin's key-down.
                if twin_down { twin_down_at } else { 0 }
            } else {
                now - (now - first_repeat) % 33
            };
            let seen = Seen {
                async_down: twin_down,
                swallowing: true,
                passing: false,
                ms_since_passed: now,
                ms_since_hook_event: now - last_hook_event,
            };
            assert_eq!(verdict(seen, &mut waiting), Verdict::Fine, "at {now} ms");
        }
        assert!(!waiting);
    }

    #[test]
    fn set_key_drops_a_press_in_progress() {
        // The only test that touches the hook's statics. No hook thread runs in tests, so
        // `set_key` changes them here and now.
        let (tx, rx) = mpsc::channel();
        EVENTS.set(tx).expect("no other test sets EVENTS");
        SWALLOWING.store(true, Ordering::Relaxed);
        PASSING.store(true, Ordering::Relaxed);
        LAST_VK.store(0xC0, Ordering::Relaxed);
        LAST_TALK_TIME.store(1_234, Ordering::Relaxed);
        // SAFETY: GetTickCount has no preconditions.
        let now = || unsafe { GetTickCount() };
        // The old key last passed through a minute ago.
        LAST_PASSED_TICK.store(now().wrapping_sub(60_000), Ordering::Relaxed);
        let f8 = ScanKey::from_code("F8").unwrap();
        set_key(f8);
        assert_eq!(TARGET.load(Ordering::Relaxed), f8.0);
        assert!(!SWALLOWING.load(Ordering::Relaxed));
        assert!(!PASSING.load(Ordering::Relaxed));
        assert_eq!(LAST_VK.load(Ordering::Relaxed), 0);
        assert_eq!(LAST_TALK_TIME.load(Ordering::Relaxed), 0);
        assert_eq!(rx.try_recv(), Ok(HookEvent::Reset));
        assert!(rx.try_recv().is_err(), "one reset");

        // F8 was just pressed in the settings window to choose it, and is still down. Until its
        // first repeat (up to the 1 s keyboard delay) the watchdog must not take it for a key
        // the hook missed, which would reinstall the hook for nothing.
        let since_passed = now().wrapping_sub(LAST_PASSED_TICK.load(Ordering::Relaxed));
        assert!(
            since_passed < 1_000,
            "stamped at set_key: {since_passed} ms"
        );
        let mut waiting = false;
        for check_at in [0, WATCHDOG_MS, 1_000] {
            let still_down = Seen {
                async_down: true,
                swallowing: false,
                passing: false,
                ms_since_passed: since_passed + check_at,
                ms_since_hook_event: since_passed + check_at,
            };
            assert_eq!(
                verdict(still_down, &mut waiting),
                Verdict::Fine,
                "{check_at} ms after set_key"
            );
        }
    }

    const VK_OEM_3: u32 = 0xC0;

    fn no_map(_: u32) -> u32 {
        panic!("not expected to map")
    }

    #[test]
    fn typed_unicode_text_is_never_the_talk_key() {
        // ')' injected as text: VK_PACKET with the character U+0029 in the scan code field.
        assert_eq!(key_of(u32::from(VK_PACKET), 0x29, false, no_map), None);
        assert_eq!(key_of(u32::from(VK_PACKET), 0x0129, false, no_map), None);
        assert_eq!(key_of(VK_OEM_3, 0x29, false, no_map), Some(BACKQUOTE));
    }

    #[test]
    fn virtual_key_only_events_are_mapped() {
        assert_eq!(key_of(VK_OEM_3, 0, false, |_| 0x29), Some(BACKQUOTE));
        assert_eq!(
            key_of(0x2D, 0, false, |_| 0xE052), // VK_INSERT
            ScanKey::from_code("Insert")
        );
    }

    #[test]
    fn event_time_comes_from_the_key_not_the_hook() {
        let now = Instant::now() + Duration::from_secs(100);
        let ms = Duration::from_millis;
        // Key moved 250 ms before the hook ran (system under load).
        assert_eq!(event_instant(now, 10_250, 10_000), now - ms(250));
        assert_eq!(event_instant(now, 10_000, 10_000), now);
        // Across the 49.7-day wrap of GetTickCount.
        assert_eq!(event_instant(now, 5, u32::MAX - 4), now - ms(10));
        // Stamped "in the future" or absurdly old: use now.
        assert_eq!(event_instant(now, 10_000, 10_016), now);
        assert_eq!(event_instant(now, 60_000, 1_000), now);
    }
}
