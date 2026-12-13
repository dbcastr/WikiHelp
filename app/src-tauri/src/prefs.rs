//! The settings file as the settings screen edits it: kept in memory, saved to `settings.json`
//! a moment after the last change (a slider being dragged writes the file once), and at once
//! when the settings window closes or the app exits.
//!
//! These are the user's settings as saved. What runs can differ for this run only: `--tts`
//! overrides the voice settings and `--data-dir` the database path; neither is ever saved.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use wikihelp_core::{OverlaySettings, Settings};

use crate::holdtap;
use crate::keys::ScanKey;

/// How long after the last change the file is written.
pub const SAVE_DELAY: Duration = Duration::from_millis(500);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct Prefs {
    /// `None` when there is no config folder: changes apply but are not saved.
    path: Option<PathBuf>,
    current: Mutex<Settings>,
    /// Changed since the last write.
    dirty: AtomicBool,
    /// Bumped by every change; a delayed save runs only if no change came after it.
    generation: AtomicU64,
    /// One write at a time.
    writing: Mutex<()>,
    /// Why the last write failed, for the settings screen.
    error: Mutex<Option<String>>,
    delay: Duration,
}

impl Prefs {
    pub fn new(path: Option<PathBuf>, settings: Settings) -> Arc<Self> {
        Self::with_delay(path, settings, SAVE_DELAY)
    }

    fn with_delay(path: Option<PathBuf>, settings: Settings, delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            path,
            current: Mutex::new(settings),
            dirty: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            writing: Mutex::new(()),
            error: Mutex::new(None),
            delay,
        })
    }

    pub fn get(&self) -> Settings {
        lock(&self.current).clone()
    }

    /// Replaces the settings and saves them shortly (see `SAVE_DELAY`).
    pub fn set(self: &Arc<Self>, settings: Settings) {
        *lock(&self.current) = settings;
        self.dirty.store(true, Ordering::SeqCst);
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let prefs = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(prefs.delay).await;
            if prefs.generation.load(Ordering::SeqCst) == generation {
                let prefs = Arc::clone(&prefs);
                // File I/O off the async workers.
                let _ = tokio::task::spawn_blocking(move || prefs.flush()).await;
            }
        });
    }

    /// Writes the file now if anything changed since the last write.
    pub fn flush(&self) {
        let _one = lock(&self.writing);
        if !self.dirty.swap(false, Ordering::SeqCst) {
            return;
        }
        let Some(path) = &self.path else {
            return;
        };
        let settings = self.get();
        let result = settings.save(path).map_err(|e| e.to_string());
        if let Err(e) = &result {
            eprintln!("settings: couldn't save {}: {e}", path.display());
            // Try again with the next change or at exit.
            self.dirty.store(true, Ordering::SeqCst);
        }
        *lock(&self.error) = result.err();
    }

    /// Why the settings could not be saved, if the last write failed.
    pub fn error(&self) -> Option<String> {
        lock(&self.error).clone()
    }
}

/// Limits for the overlay fields, in logical pixels: what the settings screen offers. A
/// hand-edited file may go beyond them; the screen brings a value back in range only when the
/// user changes it.
pub const WIDTH: (u32, u32) = (200, 1600);
pub const MAX_HEIGHT: (u32, u32) = (60, 1200);
pub const MARGIN: (i32, i32) = (0, 1000);
pub const FONT_SIZE: (f32, f32) = (10.0, 40.0);

/// Checks a change from the settings screen against `old`, the settings it replaces. Numbers
/// out of range are brought into range; a talk key the hook can't take, or a blank text field,
/// keeps its old value. Returns the settings to use and one message per value refused.
pub fn sanitize(old: &Settings, mut new: Settings) -> (Settings, Vec<String>) {
    let mut refused = Vec::new();

    if new.hotkey != old.hotkey && ScanKey::from_code(&new.hotkey).is_none() {
        refused.push(format!("{} can't be the talk key.", new.hotkey));
        new.hotkey.clone_from(&old.hotkey);
    }
    if new.hold_threshold_ms != old.hold_threshold_ms {
        let (hold, _) = holdtap::hold_threshold(new.hold_threshold_ms);
        new.hold_threshold_ms = u32::try_from(hold.as_millis()).unwrap_or(u32::MAX);
    }
    sanitize_overlay(&old.overlay, &mut new.overlay);

    if new.voice.voice.trim().is_empty() {
        new.voice.voice.clone_from(&old.voice.voice);
    }
    new.voice.piper_voice = blank_to_none(new.voice.piper_voice);
    new.microphone = blank_to_none(new.microphone);
    new.database_path = new
        .database_path
        .filter(|p| !p.as_os_str().to_string_lossy().trim().is_empty());
    (new, refused)
}

fn sanitize_overlay(old: &OverlaySettings, new: &mut OverlaySettings) {
    if new.width != old.width {
        new.width = new.width.clamp(WIDTH.0, WIDTH.1);
    }
    if new.max_height != old.max_height {
        new.max_height = new.max_height.clamp(MAX_HEIGHT.0, MAX_HEIGHT.1);
    }
    if new.margin_x != old.margin_x {
        new.margin_x = new.margin_x.clamp(MARGIN.0, MARGIN.1);
    }
    if new.margin_y != old.margin_y {
        new.margin_y = new.margin_y.clamp(MARGIN.0, MARGIN.1);
    }
    if new.font_size != old.font_size {
        new.font_size = if new.font_size.is_finite() {
            new.font_size.clamp(FONT_SIZE.0, FONT_SIZE.1)
        } else {
            old.font_size
        };
    }
    if new.opacity != old.opacity {
        new.opacity = if new.opacity.is_finite() {
            new.opacity.clamp(0.0, 1.0)
        } else {
            old.opacity
        };
    }
    for (field, previous) in [
        (&mut new.font_family, &old.font_family),
        (&mut new.text_color, &old.text_color),
        (&mut new.question_color, &old.question_color),
        (&mut new.background_color, &old.background_color),
    ] {
        let trimmed = field.trim();
        *field = if trimmed.is_empty() {
            previous.clone()
        } else {
            trimmed.to_string()
        };
    }
}

fn blank_to_none(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.trim().is_empty())
}

/// What a change to the settings touches; each part is applied on its own.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Changes {
    pub overlay: bool,
    pub hotkey: bool,
    pub hold: bool,
    pub voice: bool,
    pub whisper: bool,
    pub microphone: bool,
    pub database: bool,
}

impl Changes {
    pub fn between(old: &Settings, new: &Settings) -> Self {
        Self {
            overlay: old.overlay != new.overlay,
            hotkey: old.hotkey != new.hotkey,
            hold: old.hold_threshold_ms != new.hold_threshold_ms,
            voice: old.voice != new.voice,
            whisper: old.whisper != new.whisper,
            microphone: old.microphone != new.microphone,
            database: old.database_path != new.database_path,
        }
    }
}

#[cfg(test)]
mod tests {
    use wikihelp_core::{Corner, SpeechEngine, WhisperModel};

    use super::*;
    use crate::services::tests::temp_dir;

    #[test]
    fn out_of_range_values_are_brought_into_range() {
        let old = Settings::default();
        let mut new = old.clone();
        new.hold_threshold_ms = 20;
        new.overlay.width = 10_000;
        new.overlay.max_height = 0;
        new.overlay.margin_x = -50;
        new.overlay.font_size = f32::NAN;
        new.overlay.opacity = 1.5;
        let (s, refused) = sanitize(&old, new);
        assert!(refused.is_empty());
        assert_eq!(s.hold_threshold_ms, 150);
        assert_eq!(s.overlay.width, WIDTH.1);
        assert_eq!(s.overlay.max_height, MAX_HEIGHT.0);
        assert_eq!(s.overlay.margin_x, 0);
        assert_eq!(s.overlay.font_size, old.overlay.font_size);
        assert_eq!(s.overlay.opacity, 1.0);
    }

    #[test]
    fn unchanged_values_from_a_hand_edited_file_are_left_alone() {
        let mut old = Settings::default();
        old.overlay.width = 3_000;
        old.overlay.margin_y = -10;
        let mut new = old.clone();
        new.overlay.corner = Corner::TopRight;
        let (s, _) = sanitize(&old, new);
        assert_eq!((s.overlay.width, s.overlay.margin_y), (3_000, -10));
        assert_eq!(s.overlay.corner, Corner::TopRight);
    }

    #[test]
    fn a_key_the_hook_cant_take_or_a_blank_field_keeps_the_old_value() {
        let old = Settings::default();
        let mut new = old.clone();
        new.hotkey = "ShiftLeft".into();
        new.overlay.font_family = "   ".into();
        new.overlay.text_color = " #ff0000 ".into();
        new.microphone = Some(" ".into());
        new.database_path = Some("".into());
        new.voice.piper_voice = Some("".into());
        let (s, refused) = sanitize(&old, new);
        assert_eq!(refused, ["ShiftLeft can't be the talk key."]);
        assert_eq!(s.hotkey, "Backquote");
        assert_eq!(s.overlay.font_family, "Segoe UI");
        assert_eq!(s.overlay.text_color, "#ff0000");
        assert_eq!(s.microphone, None);
        assert_eq!(s.database_path, None);
        assert_eq!(s.voice.piper_voice, None);

        let mut new = old.clone();
        new.hotkey = "F8".into();
        assert_eq!(sanitize(&old, new).0.hotkey, "F8");
    }

    #[test]
    fn changes_name_what_to_apply() {
        let old = Settings::default();
        assert_eq!(Changes::between(&old, &old), Changes::default());
        let mut new = old.clone();
        new.overlay.opacity = 0.5;
        new.voice.engine = SpeechEngine::Piper;
        new.whisper.model = WhisperModel::SmallEn;
        assert_eq!(
            Changes::between(&old, &new),
            Changes {
                overlay: true,
                voice: true,
                whisper: true,
                ..Changes::default()
            }
        );
        let mut new = old.clone();
        new.hotkey = "F8".into();
        new.hold_threshold_ms = 500;
        new.microphone = Some("USB".into());
        new.database_path = Some("D:/wiki.db".into());
        assert_eq!(
            Changes::between(&old, &new),
            Changes {
                hotkey: true,
                hold: true,
                microphone: true,
                database: true,
                ..Changes::default()
            }
        );
    }

    #[tokio::test]
    async fn rapid_changes_are_saved_once_after_the_last_and_flush_saves_at_once() {
        let dir = temp_dir("prefs-save");
        let path = dir.join("settings.json");
        let prefs = Prefs::with_delay(
            Some(path.clone()),
            Settings::default(),
            Duration::from_millis(150),
        );
        for width in 300..320 {
            let mut s = prefs.get();
            s.overlay.width = width;
            prefs.set(s);
        }
        assert!(!path.exists(), "nothing written while changes keep coming");
        // Written once the changes stop (on a busy machine, maybe well after the delay).
        let mut written = None;
        for _ in 0..500 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            if path.is_file() {
                written = Some(Settings::load(&path).unwrap().overlay.width);
                break;
            }
        }
        assert_eq!(written, Some(319), "the last change, written once");

        let mut s = prefs.get();
        s.hotkey = "F8".into();
        prefs.set(s);
        prefs.flush();
        assert_eq!(Settings::load(&path).unwrap().hotkey, "F8");
        assert_eq!(prefs.error(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_save_is_reported_and_tried_again() {
        let dir = temp_dir("prefs-fail");
        // A folder where the file should be: the write fails.
        let path = dir.join("settings.json");
        std::fs::create_dir_all(&path).unwrap();
        let prefs = Prefs::with_delay(Some(path.clone()), Settings::default(), Duration::ZERO);
        prefs.dirty.store(true, Ordering::SeqCst);
        prefs.flush();
        assert!(prefs.error().is_some());
        std::fs::remove_dir_all(&path).unwrap();
        prefs.flush();
        assert_eq!(prefs.error(), None);
        assert!(path.is_file());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
