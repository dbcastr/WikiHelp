//! User settings, stored as JSON in the app config folder. API keys are NOT here: they live in
//! the OS credential store. The saved stage is not here either: the answerer owns it.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{Error, Result};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Talk key, as a `KeyboardEvent.code` name. Default `Backquote` (the `` ` `` key).
    pub hotkey: String,
    /// Presses shorter than this are taps (toggle the overlay); longer ones record.
    pub hold_threshold_ms: u32,
    pub overlay: OverlaySettings,
    pub voice: VoiceSettings,
    pub whisper: WhisperSettings,
    /// Microphone device name; `None` uses the system default.
    pub microphone: Option<String>,
    /// Wiki database; `None` uses `wiki.db` in the app data folder.
    pub database_path: Option<PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            hotkey: "Backquote".into(),
            hold_threshold_ms: 300,
            overlay: OverlaySettings::default(),
            voice: VoiceSettings::default(),
            whisper: WhisperSettings::default(),
            microphone: None,
            database_path: None,
        }
    }
}

impl Settings {
    /// Reads settings from `path`. A missing file gives the defaults; unknown or missing
    /// fields fall back to their defaults, so old files keep working. A field with an invalid
    /// value (a typo such as `"engine": "pipr"`, a wrong type) is ignored on its own and keeps
    /// its default; the rest of the file still applies. Use [`Settings::load_with_warnings`] to
    /// learn which fields were ignored. Only a file that is not JSON at all is an error.
    pub fn load(path: &Path) -> Result<Self> {
        Self::load_with_warnings(path).map(|(settings, _)| settings)
    }

    /// Like [`Settings::load`], also returning one message per ignored field, e.g.
    /// `voice.engine: unknown variant "pipr" …; using the default`.
    pub fn load_with_warnings(path: &Path) -> Result<(Self, Vec<String>)> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::from_json_lenient(&text)
                .map_err(|e| Error::Settings(format!("{}: {e}", path.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((Self::default(), Vec::new())),
            Err(e) => Err(e.into()),
        }
    }

    /// Parses settings JSON, keeping every valid field and dropping invalid ones (see `load`).
    pub fn from_json_lenient(text: &str) -> std::result::Result<(Self, Vec<String>), String> {
        // Notepad and PowerShell 5.1 may write a UTF-8 byte-order mark, which serde_json rejects.
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let user: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
        // Fast path: the whole file is valid.
        if let Ok(settings) = serde_json::from_value::<Self>(user.clone()) {
            return Ok((settings, Vec::new()));
        }
        if !user.is_object() {
            return Err("settings must be a JSON object".into());
        }
        let mut merged = serde_json::to_value(Self::default()).map_err(|e| e.to_string())?;
        let mut warnings = Vec::new();
        apply_lenient(&mut merged, &mut Vec::new(), &user, &mut warnings);
        let settings = serde_json::from_value(merged).map_err(|e| e.to_string())?;
        Ok((settings, warnings))
    }

    /// Writes settings to `path` as pretty JSON, creating the folder if needed.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text =
            serde_json::to_string_pretty(self).map_err(|e| Error::Settings(e.to_string()))?;
        std::fs::write(path, text)?;
        Ok(())
    }
}

/// Copies each field of `user` into `merged` (a valid serialized `Settings`) one at a time,
/// keeping a field only if the whole document still deserializes. Objects are merged
/// field by field; unknown keys are skipped silently (serde would ignore them anyway).
fn apply_lenient(
    merged: &mut serde_json::Value,
    path: &mut Vec<String>,
    user: &serde_json::Value,
    warnings: &mut Vec<String>,
) {
    let Some(fields) = user.as_object() else {
        return;
    };
    for (key, value) in fields {
        path.push(key.clone());
        let target_is_object = value_at(merged, path).map(|v| v.is_object());
        match target_is_object {
            None => {} // unknown key
            Some(true) if value.is_object() => apply_lenient(merged, path, value, warnings),
            Some(_) => {
                let mut candidate = merged.clone();
                if let Some(slot) = value_at_mut(&mut candidate, path) {
                    *slot = value.clone();
                }
                match serde_json::from_value::<Settings>(candidate.clone()) {
                    Ok(_) => *merged = candidate,
                    Err(e) => warnings.push(format!("{}: {e}; using the default", path.join("."))),
                }
            }
        }
        path.pop();
    }
}

fn value_at<'a>(root: &'a serde_json::Value, path: &[String]) -> Option<&'a serde_json::Value> {
    path.iter().try_fold(root, |v, key| v.get(key))
}

fn value_at_mut<'a>(
    root: &'a mut serde_json::Value,
    path: &[String],
) -> Option<&'a mut serde_json::Value> {
    path.iter().try_fold(root, |v, key| v.get_mut(key))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OverlaySettings {
    /// Screen corner the overlay is anchored to.
    pub corner: Corner,
    /// Distance from the anchored corner, in logical pixels.
    pub margin_x: i32,
    pub margin_y: i32,
    /// Width and maximum height, in logical pixels.
    pub width: u32,
    pub max_height: u32,
    /// Background opacity, 0.0–1.0. Text stays fully opaque.
    pub opacity: f32,
    pub font_family: String,
    /// Font size in logical pixels.
    pub font_size: f32,
    /// CSS colours.
    pub text_color: String,
    pub question_color: String,
    pub background_color: String,
}

impl Default for OverlaySettings {
    fn default() -> Self {
        Self {
            corner: Corner::BottomLeft,
            margin_x: 24,
            margin_y: 24,
            width: 420,
            max_height: 320,
            opacity: 0.75,
            font_family: "Segoe UI".into(),
            font_size: 16.0,
            text_color: "#ffffff".into(),
            question_color: "#b8b8b8".into(),
            background_color: "#000000".into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Corner {
    TopLeft,
    TopRight,
    #[default]
    BottomLeft,
    BottomRight,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceSettings {
    /// Speak answers aloud after showing them.
    pub enabled: bool,
    /// Which engine speaks. The other one is not used unless it is the fallback below.
    pub engine: SpeechEngine,
    /// OpenAI TTS voice name.
    pub voice: String,
    /// Piper voice model name; `None` uses the voice crate's default voice.
    pub piper_voice: Option<String>,
    /// When the engine is OpenAI and OpenAI cannot be used (no key, offline, API error such as
    /// a retired model), speak the answer with Piper instead, if a Piper voice is installed.
    pub fallback_to_piper: bool,
}

impl Default for VoiceSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            engine: SpeechEngine::OpenAi,
            voice: "alloy".into(),
            piper_voice: None,
            fallback_to_piper: true,
        }
    }
}

/// Text-to-speech engine for spoken replies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechEngine {
    /// OpenAI's Speech API (needs an OpenAI key; its models shut down on 2027-01-06).
    #[default]
    OpenAi,
    /// Piper, a local neural voice running on this PC (free, offline).
    Piper,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WhisperSettings {
    pub model: WhisperModel,
    /// Skip the GPU (Vulkan) and transcribe on the CPU.
    pub force_cpu: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum WhisperModel {
    /// Default; fast enough on CPU.
    #[default]
    #[serde(rename = "base.en")]
    BaseEn,
    /// Offered when a GPU is found.
    #[serde(rename = "small.en")]
    SmallEn,
}

impl WhisperModel {
    /// Model name as used in whisper.cpp file names (`ggml-<name>.bin`).
    pub fn name(self) -> &'static str {
        match self {
            Self::BaseEn => "base.en",
            Self::SmallEn => "small.en",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_round_trip_and_partial_files() {
        let s = Settings::default();
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<Settings>(&json).unwrap(), s);

        let partial: Settings =
            serde_json::from_str(r#"{"hotkey":"F8","whisper":{"model":"small.en"}}"#).unwrap();
        assert_eq!(partial.hotkey, "F8");
        assert_eq!(partial.whisper.model, WhisperModel::SmallEn);
        assert_eq!(partial.hold_threshold_ms, 300);
        assert_eq!(partial.overlay.corner, Corner::BottomLeft);
        assert_eq!(partial.voice.engine, SpeechEngine::OpenAi);
        assert!(partial.voice.fallback_to_piper);

        // Files written before the engine fields existed still load.
        let old: Settings =
            serde_json::from_str(r#"{"voice":{"enabled":true,"voice":"marin"}}"#).unwrap();
        assert!(old.voice.enabled);
        assert_eq!(old.voice.voice, "marin");
        assert_eq!(old.voice.engine, SpeechEngine::OpenAi);
        assert_eq!(old.voice.piper_voice, None);

        let piper: Settings = serde_json::from_str(
            r#"{"voice":{"engine":"piper","piper_voice":"en_US-example-medium"}}"#,
        )
        .unwrap();
        assert_eq!(piper.voice.engine, SpeechEngine::Piper);
        assert_eq!(
            piper.voice.piper_voice.as_deref(),
            Some("en_US-example-medium")
        );
    }

    #[test]
    fn an_invalid_field_keeps_the_rest_of_the_file() {
        let (s, warnings) = Settings::from_json_lenient(
            r#"{
                "hotkey": "F8",
                "hold_threshold_ms": "fast",
                "overlay": {"corner": "middle", "width": 600},
                "voice": {"enabled": true, "engine": "pipr", "voice": "marin"},
                "whisper": {"model": "huge.en", "force_cpu": true},
                "not_a_setting": 1
            }"#,
        )
        .unwrap();
        assert_eq!(s.hotkey, "F8");
        assert_eq!(s.hold_threshold_ms, 300);
        assert_eq!(s.overlay.corner, Corner::BottomLeft);
        assert_eq!(s.overlay.width, 600);
        assert!(s.voice.enabled);
        assert_eq!(s.voice.engine, SpeechEngine::OpenAi);
        assert_eq!(s.voice.voice, "marin");
        assert_eq!(s.whisper.model, WhisperModel::BaseEn);
        assert!(s.whisper.force_cpu);

        let fields: Vec<&str> = warnings
            .iter()
            .map(|w| w.split(':').next().unwrap())
            .collect();
        assert_eq!(
            fields,
            [
                "hold_threshold_ms",
                "overlay.corner",
                "voice.engine",
                "whisper.model"
            ]
        );
    }

    #[test]
    fn a_valid_file_has_no_warnings_and_garbage_is_an_error() {
        let (s, warnings) =
            Settings::from_json_lenient(r#"{"voice":{"piper_voice":"x"}}"#).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(s.voice.piper_voice.as_deref(), Some("x"));

        let (s, _) = Settings::from_json_lenient("\u{feff}{\"voice\":{\"enabled\":true}}").unwrap();
        assert!(s.voice.enabled, "a UTF-8 byte-order mark is accepted");

        assert!(Settings::from_json_lenient("not json").is_err());
        assert!(Settings::from_json_lenient("[1, 2]").is_err());
        // A section of the wrong shape is dropped as a whole.
        let (s, warnings) = Settings::from_json_lenient(r#"{"voice": 5, "hotkey": "F9"}"#).unwrap();
        assert_eq!(s.hotkey, "F9");
        assert_eq!(s.voice, VoiceSettings::default());
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn load_missing_file_gives_defaults() {
        let path = std::env::temp_dir().join("wikihelp-core-test-missing/settings.json");
        assert_eq!(Settings::load(&path).unwrap(), Settings::default());
    }

    #[test]
    fn save_then_load() {
        let dir = std::env::temp_dir().join(format!("wikihelp-core-test-{}", std::process::id()));
        let path = dir.join("settings.json");
        let mut s = Settings::default();
        s.voice.enabled = true;
        s.save(&path).unwrap();
        assert_eq!(Settings::load(&path).unwrap(), s);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
