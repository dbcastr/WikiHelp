//! WikiHelp's shared contract: the types and traits every crate builds against, the SQLite
//! schema written by `ingest` and read by `answer` / `voice`, settings, and app paths.
//!
//! Only the lead edits this crate. Other agents request changes instead of making them.

pub mod error;
pub mod paths;
pub mod schema;
pub mod settings;
pub mod text;
pub mod traits;
pub mod types;

pub use error::{Error, Result};
pub use settings::{
    Corner, OverlaySettings, Settings, SpeechEngine, VoiceSettings, WhisperModel, WhisperSettings,
};
pub use text::normalize_name;
pub use traits::{Answerer, Recorder, Retriever, Speaker, Transcriber};
pub use types::{
    Answer, AudioClip, Excerpt, ExcerptKind, Ingredient, QuestionKind, Recipe, Stage,
    WHISPER_SAMPLE_RATE,
};
