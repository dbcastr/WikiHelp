//! Voice layer: microphone capture, local Whisper transcription and spoken replies (PLAN steps
//! 12, 13 and 15).
//!
//! - [`MicRecorder`] implements `wikihelp_core::Recorder`: opens the microphone on `start`
//!   (key-down), returns 16 kHz mono audio on `stop`, discards it on `cancel` (a tap). A clip
//!   for which [`reached_recording_cap`] is true hit the 30 s cap and is not to be sent.
//! - [`WhisperTranscriber`] implements `wikihelp_core::Transcriber`: whisper.cpp on a Vulkan
//!   GPU with automatic CPU fallback, biased with the names in `vocabulary.txt`, behind a
//!   silence check and a voice-activity model so noise never becomes a question.
//! - [`models`] knows the model files and downloads them on first run.
//! - [`TtsSpeaker`] implements `wikihelp_core::Speaker`: OpenAI text to speech ([`OpenAiTts`])
//!   or Piper, a local voice ([`PiperSpeech`]), streamed to the default output device, with
//!   Piper as the fallback when OpenAI can't be used; stopped at once by `stop` or a newer
//!   `speak`.
//!
//! App wiring: call [`silence_native_logs`] once at start-up. On first run
//! `download_model(models_dir, settings.whisper.model, progress)`; then on a blocking thread
//! `WhisperTranscriber::open(models_dir, model, force_cpu)` and
//! `MicRecorder::new(settings.microphone.as_deref())`. `models_dir` is `data/models` in
//! development and `<app data>/models` when installed.
//!
//! Speech: `download_piper(models_dir, settings.voice.piper_voice.as_deref(), progress)` once
//! (about 85 MB: the engine and one voice), then
//! `TtsSpeaker::from_settings(&settings.voice, openai, piper, Arc::new(DefaultOutput))` with
//! `openai = Arc::new(OpenAiTts::new(TtsConfig::default(), key)?)` (key from the credential
//! store; keep the `Arc` for `set_api_key`) and
//! `piper = Arc::new(PiperSpeech::new(models_dir, settings.voice.piper_voice.as_deref()))`.
//! The settings screen lists [`tts::voices`] (OpenAI), [`piper::piper_voices`] (downloadable)
//! and [`piper::installed_piper_voices`].
//!
//! Building needs the Vulkan SDK (`VULKAN_SDK`), LLVM (libclang, for bindgen), CMake and Ninja,
//! and whisper.cpp's build must be pointed at `cmake/short-paths.cmake` through
//! `CMAKE_PROJECT_INCLUDE` (see that file for why). The Vulkan loader (`vulkan-1.dll`) is not
//! shipped and binaries that link this crate don't import it: without it WikiHelp still starts
//! and Whisper runs on the CPU ([`vulkan_loader_present`] tells whether it is installed). After
//! a recorded GPU crash, call [`disable_vulkan`] at start-up, before anything that can start
//! Vulkan: Whisper then stays on the CPU and away from the graphics driver for the whole process
//! ([`vulkan_disabled`] tells whether it is off).

pub mod audio;
mod cpu_load;
mod job;
pub mod models;
pub mod piper;
pub mod playback;
pub mod recorder;
pub mod speaker;
pub mod tts;
pub mod vocabulary;
mod vulkan_loader;
pub mod whisper;

pub use models::{ModelFile, download_model, is_downloaded};
pub use piper::{
    DEFAULT_PIPER_VOICE, PiperSpeech, PiperVoice, download_piper, installed_piper_voices,
    is_piper_installed, piper_voices,
};
pub use playback::{AudioOutput, DefaultOutput, PlaybackQueue, SpeechTimings, default_speaker};
pub use recorder::{MicRecorder, default_microphone, list_microphones, reached_recording_cap};
pub use speaker::TtsSpeaker;
pub use tts::{OpenAiTts, PcmStream, SpeechClient, TtsConfig};
pub use vulkan_loader::{disable_vulkan, vulkan_disabled, vulkan_loader_present};
pub use whisper::{
    Backend, GpuInfo, WhisperTranscriber, gpus, offered_models, prompt_token_count,
    silence_native_logs,
};
