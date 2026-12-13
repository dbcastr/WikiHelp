//! The seams between crates. Each has a real implementation in its owning crate and fakes in
//! tests, so nothing here ever needs a network call or a microphone to test.
//!
//! Local work (recording, transcription, retrieval) is synchronous: the app runs it on a
//! blocking thread. Network work (Claude, OpenAI TTS) is async.

use async_trait::async_trait;

use crate::{Answer, AudioClip, Excerpt, Result, Stage};

/// Microphone capture while the talk key is held. Owned by `voice`.
///
/// The device is chosen when the recorder is built (from `Settings::microphone`).
pub trait Recorder: Send + Sync {
    /// Starts recording. Calling it while already recording restarts the recording.
    fn start(&self) -> Result<()>;
    /// Stops recording and returns the audio, resampled to mono `WHISPER_SAMPLE_RATE`.
    fn stop(&self) -> Result<AudioClip>;
    /// Stops recording and discards the audio (e.g. the press turned out to be a tap).
    fn cancel(&self);
}

/// Speech to text. Owned by `voice` (local Whisper).
pub trait Transcriber: Send + Sync {
    /// Transcribes a clip to text. Returns an empty string for silence.
    fn transcribe(&self, clip: &AudioClip) -> Result<String>;
}

/// Finds wiki excerpts for a question. Owned by `answer`.
pub trait Retriever: Send + Sync {
    /// Returns at most `limit` excerpts, best first: title/alias matches, then recipe rows for
    /// crafting questions, then full-text matches.
    fn retrieve(&self, question: &str, limit: usize) -> Result<Vec<Excerpt>>;
}

/// Turns a question into an answer: cache, retrieval, follow-up memory, saved stage and the
/// Claude call. Owned by `answer`. This is the only answering entry point the app uses.
#[async_trait]
pub trait Answerer: Send + Sync {
    /// Answers a question. Fails with `Error::Offline` when Claude cannot be reached and
    /// `Error::MissingKey` when no Claude key is set.
    async fn ask(&self, question: &str) -> Result<Answer>;
    /// The saved stage, if the user has told us one.
    fn stage(&self) -> Option<Stage>;
    /// Replaces the saved stage; `None` resets it (settings screen).
    fn set_stage(&self, stage: Option<Stage>) -> Result<()>;
}

/// Text to speech and playback. Owned by `voice` (OpenAI TTS).
#[async_trait]
pub trait Speaker: Send + Sync {
    /// Speaks `text` with the named voice. Resolves when playback finishes, or with
    /// `Error::Cancelled` if `stop` was called first.
    async fn speak(&self, text: &str, voice: &str) -> Result<()>;
    /// Stops playback now (answer dismissed or a new question started). No-op when silent.
    fn stop(&self);
}
