//! Local speech to text with whisper.cpp (PLAN step 13).
//!
//! One binary for every PC: whisper.cpp is built with the Vulkan backend, which runs on NVIDIA,
//! AMD and Intel GPUs. If the Vulkan loader is not installed (see `vulkan_loader.rs`), Vulkan
//! has no usable GPU, loading or warming up on the GPU fails, or the user forces CPU mode, the
//! same model runs on the CPU instead.
//!
//! Before Whisper sees a clip, two gates decide whether anyone spoke: a level check (silence)
//! and the Silero voice-activity model (noise, clicks, hum). Whisper turns non-speech into
//! text such as "you", and with the vocabulary prompt into names such as "Power Cell", which
//! would reach Claude as a question. With the voice-activity model the level check is lenient
//! (about -54 dBFS) so quiet speakers get through; without it, it stays at about -46 dBFS.

use std::ffi::{CStr, c_int};
use std::path::Path;
use std::sync::{Mutex, MutexGuard, Once};

use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperVadContext,
    WhisperVadContextParams, WhisperVadParams,
};
use wikihelp_core::{AudioClip, Error, Result, Transcriber, WHISPER_SAMPLE_RATE, WhisperModel};

use crate::models::ModelFile;
use crate::{audio, cpu_load, vocabulary};

/// A Vulkan GPU whisper.cpp can use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuInfo {
    pub name: String,
    pub vram_bytes: u64,
}

/// Serializes native set-up: ggml's Vulkan start-up and device creation are not thread-safe
/// (two model loads at once, or `gpus()` during a load, crash with an access violation).
/// Transcribing on several contexts at once, and dropping one while another runs, are safe.
static NATIVE_SETUP: Mutex<()> = Mutex::new(());

/// `true` if ggml's Vulkan backend started. Call with [`NATIVE_SETUP`] held.
///
/// After [`crate::disable_vulkan`], or without the Vulkan loader
/// ([`crate::vulkan_loader_present`]), it returns `false` at once.
/// Without a usable driver (a VM, the Basic Display Adapter, an old integrated GPU, a Vulkan
/// 1.1 loader), ggml's Vulkan start-up throws a C++ exception. Reached through
/// `whisper_rs::vulkan::list_devices` it would cross into Rust and abort the process.
/// `ggml_backend_vk_reg` runs the same start-up inside try/catch and returns null instead. A
/// failed start-up is retried (and caught) on every call; a successful one is kept for the
/// process, so later calls return at once.
fn vulkan_started() -> bool {
    // Disabled first: then the loader is not even loaded.
    if crate::vulkan_disabled() || !crate::vulkan_loader_present() {
        return false;
    }
    // SAFETY: takes no arguments and returns a pointer to a static or null; C++ exceptions are
    // caught inside.
    unsafe { !whisper_rs_sys::ggml_backend_vk_reg().is_null() }
}

/// The Vulkan GPUs whisper.cpp sees, discrete before integrated. Empty without the Vulkan
/// loader or a usable Vulkan driver.
pub fn gpus() -> Vec<GpuInfo> {
    let _setup = lock(&NATIVE_SETUP);
    if !vulkan_started() {
        return Vec::new();
    }
    whisper_rs::vulkan::list_devices()
        .into_iter()
        .map(|d| GpuInfo {
            name: d.name,
            vram_bytes: d.vram.total as u64,
        })
        .collect()
}

/// The GPU whisper.cpp will run on when asked to use one: the first GPU or integrated GPU in
/// ggml's backend registry, chosen the way `whisper_backend_init_gpu` chooses it. `None` means
/// whisper.cpp would quietly stay on the CPU.
fn whisper_gpu() -> Option<String> {
    use whisper_rs_sys::{
        ggml_backend_dev_count, ggml_backend_dev_description, ggml_backend_dev_get,
        ggml_backend_dev_type, ggml_backend_dev_type_GGML_BACKEND_DEVICE_TYPE_GPU as GPU,
        ggml_backend_dev_type_GGML_BACKEND_DEVICE_TYPE_IGPU as IGPU,
    };
    let _setup = lock(&NATIVE_SETUP);
    if !vulkan_started() {
        return None;
    }
    // SAFETY: the registry is built on first use (its Vulkan start-up catches exceptions);
    // indices come from ggml_backend_dev_count; descriptions are NUL-terminated strings owned
    // by the device, copied before returning.
    unsafe {
        (0..ggml_backend_dev_count()).find_map(|i| {
            let dev = ggml_backend_dev_get(i);
            let kind = ggml_backend_dev_type(dev);
            let description = ggml_backend_dev_description(dev);
            ((kind == GPU || kind == IGPU) && !description.is_null())
                .then(|| CStr::from_ptr(description).to_string_lossy().into_owned())
        })
    }
}

/// Models the settings screen offers: `base.en` always, `small.en` too when whisper.cpp has a
/// GPU to run on (on the CPU, small.en takes about 5 s per question).
pub fn offered_models() -> Vec<WhisperModel> {
    if whisper_gpu().is_none() {
        vec![WhisperModel::BaseEn]
    } else {
        vec![WhisperModel::BaseEn, WhisperModel::SmallEn]
    }
}

/// Sends whisper.cpp and ggml log output nowhere instead of stderr. Permanent for the process.
///
/// Call once at start-up, before any model is loaded or [`gpus`] is called: it swaps the native
/// log callback, which a load on another thread may be using. Later calls do nothing.
pub fn silence_native_logs() {
    whisper_rs::install_logging_hooks();
}

/// Length in tokens of the whole vocabulary prompt (`vocabulary.txt`) with the tokenizer of
/// the Whisper model at `model_path`, before [`vocabulary::MAX_PROMPT_TOKENS`] cuts it.
/// Loads the model on the CPU under the native-setup lock, so it is safe next to other loads;
/// takes about a quarter of a second.
pub fn prompt_token_count(model_path: &Path) -> Result<usize> {
    if !model_path.is_file() {
        return Err(Error::Audio(format!(
            "Whisper model not found: {}",
            model_path.display()
        )));
    }
    let mut params = WhisperContextParameters::default();
    params.use_gpu(false);
    // Load, tokenize and free all under the lock: the last two take milliseconds.
    let _setup = lock(&NATIVE_SETUP);
    let ctx = WhisperContext::new_with_params(model_path, params).map_err(whisper_err)?;
    let tokens = ctx
        .tokenize(&vocabulary::prompt_text(), 1024)
        .map_err(whisper_err)?;
    Ok(tokens.len())
}

/// Prints a warning to stderr the first time `once` is passed.
fn warn_once(once: &'static Once, message: impl FnOnce() -> String) {
    once.call_once(|| eprintln!("voice: {}", message()));
}

/// Where the model runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backend {
    /// Vulkan, on the named GPU.
    Gpu(String),
    Cpu,
}

impl std::fmt::Display for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Gpu(name) => write!(f, "GPU ({name})"),
            Self::Cpu => f.write_str("CPU"),
        }
    }
}

/// [`Transcriber`] backed by a whisper.cpp model, biased toward Terraria names.
pub struct WhisperTranscriber {
    state: Mutex<whisper_rs::WhisperState>,
    /// Silero voice-activity model; `None` leaves only the level check.
    vad: Option<Mutex<WhisperVadContext>>,
    /// `vocabulary.txt` as Whisper tokens.
    prompt: Vec<c_int>,
    backend: Backend,
    threads: c_int,
}

impl WhisperTranscriber {
    /// Loads `model` and, if present, the voice-activity model from `models_dir` (as downloaded
    /// by [`crate::download_model`]), ready for a fast first question. Without the
    /// voice-activity model it still works, with only the silence check, and warns once on
    /// stderr. Takes about half a second on a GPU with a warm driver cache (the very first run
    /// on a PC can take 15 s while the driver compiles its shaders) and about 0.2 s on the CPU.
    pub fn open(models_dir: &Path, model: WhisperModel, force_cpu: bool) -> Result<Self> {
        static NO_VAD: Once = Once::new();
        let mut t = Self::load(&ModelFile::for_model(model).path(models_dir), force_cpu)?;
        if let Err(e) = t.add_vad(&ModelFile::VAD.path(models_dir)) {
            warn_once(&NO_VAD, || {
                format!("{e}; noise may be transcribed (download the models again to fix)")
            });
        }
        Ok(t)
    }

    /// Loads a Whisper model file, without the voice-activity model. Uses the GPU whisper.cpp
    /// picks, warmed up, unless `force_cpu` is set or there is none; if loading or warming up on
    /// the GPU fails, loads on the CPU instead. [`Self::backend`] tells which.
    ///
    /// A CPU load is not warmed up: its first transcription is as fast as later ones (measured
    /// 1.07–1.14 s against 1.05 s for base.en), and a warm-up decode with every core busy (an
    /// ongoing build, say) took up to a minute, since ggml's CPU threads spin-wait for each other.
    pub fn load(model_path: &Path, force_cpu: bool) -> Result<Self> {
        static GPU_FAILED: Once = Once::new();
        if !model_path.is_file() {
            return Err(Error::Audio(format!(
                "Whisper model not found: {}",
                model_path.display()
            )));
        }
        if !force_cpu && let Some(gpu) = whisper_gpu() {
            match Self::load_on(model_path, Backend::Gpu(gpu.clone())).and_then(Self::warmed) {
                Ok(t) => return Ok(t),
                Err(e) => warn_once(&GPU_FAILED, || {
                    format!("Whisper failed on {gpu} ({e}); using the CPU")
                }),
            }
        }
        Self::load_on(model_path, Backend::Cpu)
    }

    fn load_on(model_path: &Path, backend: Backend) -> Result<Self> {
        let mut params = WhisperContextParameters::default();
        params.use_gpu(matches!(backend, Backend::Gpu(_)));
        let (ctx, state) = {
            let _setup = lock(&NATIVE_SETUP);
            let ctx = WhisperContext::new_with_params(model_path, params).map_err(whisper_err)?;
            let state = ctx.create_state().map_err(whisper_err)?;
            (ctx, state)
        };
        let mut prompt = ctx
            .tokenize(&vocabulary::prompt_text(), 1024)
            .map_err(whisper_err)?;
        // Over budget, whisper.cpp would drop the *first* names; drop the last ones instead.
        prompt.truncate(vocabulary::MAX_PROMPT_TOKENS);
        Ok(Self {
            state: Mutex::new(state),
            vad: None,
            prompt,
            backend,
            threads: default_threads(),
        })
    }

    /// Adds the Silero voice-activity model ([`ModelFile::VAD`]); it runs on the CPU in about
    /// 10 ms per clip.
    pub fn with_vad(mut self, vad_model_path: &Path) -> Result<Self> {
        self.add_vad(vad_model_path)?;
        Ok(self)
    }

    fn add_vad(&mut self, vad_model_path: &Path) -> Result<()> {
        if !vad_model_path.is_file() {
            return Err(Error::Audio(format!(
                "voice activity model not found: {}",
                vad_model_path.display()
            )));
        }
        let path = vad_model_path
            .to_str()
            .ok_or_else(|| Error::Audio("model path is not valid Unicode".into()))?;
        let mut params = WhisperVadContextParams::new();
        params.set_use_gpu(false);
        params.set_n_threads(1);
        // whisper-rs leaks this path string once per load; harmless for a model loaded once.
        let vad = {
            let _setup = lock(&NATIVE_SETUP);
            WhisperVadContext::new(path, params).map_err(whisper_err)?
        };
        self.vad = Some(Mutex::new(vad));
        Ok(())
    }

    /// Sets the most CPU threads whisper.cpp uses (default: see `default_threads`). On the CPU a
    /// transcription uses fewer while other programs keep the CPUs busy (see `cpu_load.rs`).
    pub fn with_threads(mut self, threads: usize) -> Self {
        self.threads = threads.clamp(1, 64) as c_int;
        self
    }

    /// Runs one throwaway transcription on the GPU so the first real question doesn't pay for
    /// one-time setup (Vulkan compiles its shader pipelines on first use; the driver caches
    /// them), and so a GPU that loads but can't compute is caught while the CPU is still an
    /// option.
    fn warmed(self) -> Result<Self> {
        let samples: Vec<f32> = (0..WHISPER_SAMPLE_RATE)
            .map(|i| 0.05 * (i as f32 * 0.1).sin())
            .collect();
        self.decode(&samples, true)?;
        Ok(self)
    }

    /// Where the model runs.
    pub fn backend(&self) -> &Backend {
        &self.backend
    }

    /// `true` if the voice-activity model is loaded.
    pub fn has_vad(&self) -> bool {
        self.vad.is_some()
    }

    /// Length of the vocabulary prompt in tokens.
    pub fn prompt_tokens(&self) -> usize {
        self.prompt.len()
    }

    /// The level below which a clip is silence: [`audio::SILENCE_RMS`] (about -54 dBFS) with
    /// the voice-activity model, the stricter [`audio::SILENCE_RMS_WITHOUT_VAD`] (about
    /// -46 dBFS) without it.
    pub fn silence_gate(&self) -> f32 {
        if self.vad.is_some() {
            audio::SILENCE_RMS
        } else {
            audio::SILENCE_RMS_WITHOUT_VAD
        }
    }

    /// Whether the 16 kHz clip contains speech: louder than [`Self::silence_gate`], and (with
    /// the voice-activity model) at least one stretch of speech of 250 ms or more.
    pub fn speech_detected(&self, samples: &[f32]) -> Result<bool> {
        if audio::is_silent(samples, self.silence_gate()) {
            return Ok(false);
        }
        let Some(vad) = &self.vad else {
            return Ok(true);
        };
        let segments = lock(vad)
            .segments_from_samples(WhisperVadParams::new(), samples)
            .map_err(whisper_err)?;
        Ok(segments.num_segments() > 0)
    }

    /// Transcribes 16 kHz mono samples, with or without the vocabulary prompt. Returns an
    /// empty string when no speech is detected.
    pub fn transcribe_samples(&self, samples: &[f32], use_vocabulary: bool) -> Result<String> {
        if !self.speech_detected(samples)? {
            return Ok(String::new());
        }
        self.decode(samples, use_vocabulary)
    }

    /// Threads for the next decode. On the CPU, at most the idle logical CPUs minus one, as
    /// measured over the last 50 ms or so, from key-up ([`cpu_load`]): ggml's threads spin-wait
    /// for each other, so more threads than free CPUs makes a decode many times slower. Where
    /// the load can't be read, and on a GPU, the set number.
    fn decode_threads(&self) -> c_int {
        match self.backend {
            Backend::Cpu => cpu_load::idle_fraction().map_or(self.threads, |idle| {
                cpu_load::threads_for_load(self.threads, logical_cpus(), idle)
            }),
            Backend::Gpu(_) => self.threads,
        }
    }

    /// Runs Whisper on the samples, without the speech gates.
    fn decode(&self, samples: &[f32], use_vocabulary: bool) -> Result<String> {
        let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 5 });
        params.set_n_threads(self.decode_threads());
        // The encoder always reads a full 30 s window: trimming it (`set_audio_ctx`) to the
        // clip length was tried and truncated or looped most transcripts.
        params.set_translate(false);
        params.set_no_context(true);
        params.set_single_segment(true);
        params.set_no_timestamps(true);
        params.set_print_special(false);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_timestamps(false);
        params.set_suppress_blank(true);
        params.set_suppress_nst(true);
        if use_vocabulary {
            params.set_tokens(&self.prompt);
        }
        // Language stays at the default "en" (set_language would leak a C string per call).

        let mut state = lock(&self.state);
        state.full(params, samples).map_err(whisper_err)?;
        let mut text = String::new();
        for segment in state.as_iter() {
            text.push_str(&segment.to_str_lossy().map_err(whisper_err)?);
            text.push(' ');
        }
        Ok(clean_transcript(&text))
    }
}

impl Transcriber for WhisperTranscriber {
    fn transcribe(&self, clip: &AudioClip) -> Result<String> {
        if clip.sample_rate == WHISPER_SAMPLE_RATE {
            self.transcribe_samples(&clip.samples, true)
        } else {
            let samples =
                audio::resample(clip.samples.clone(), clip.sample_rate, WHISPER_SAMPLE_RATE)?;
            self.transcribe_samples(&samples, true)
        }
    }
}

/// Threads for whisper.cpp on this PC; see [`threads_for`].
fn default_threads() -> c_int {
    threads_for(logical_cpus())
}

/// Logical CPUs this process can use.
fn logical_cpus() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get())
}

/// Leaves two logical CPUs to Terraria and the system, and uses at most 8: on a
/// 6-core/12-thread Ryzen, 8 threads beat 4, 6 and 12 (1.36 s per clip against 1.87, 1.49 and
/// 2.02 s), while a 4-core/8-thread laptop gets 6 instead of saturating every core mid-game.
fn threads_for(logical_cpus: usize) -> c_int {
    logical_cpus.saturating_sub(2).clamp(1, 8) as c_int
}

/// Trims whitespace and drops non-speech annotations such as "[BLANK_AUDIO]" or "(music)".
fn clean_transcript(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut depth = 0u32;
    for c in raw.chars() {
        match c {
            '[' | '(' => depth += 1,
            ']' | ')' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn whisper_err(e: whisper_rs::WhisperError) -> Error {
    Error::Audio(format!("whisper: {e}"))
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_transcripts() {
        assert_eq!(
            clean_transcript("  How do I craft the Zenith?  "),
            "How do I craft the Zenith?"
        );
        assert_eq!(clean_transcript(" [BLANK_AUDIO] "), "");
        assert_eq!(clean_transcript("(music)"), "");
        assert_eq!(
            clean_transcript(" Where is the  [inaudible] Dungeon? "),
            "Where is the Dungeon?"
        );
        assert_eq!(clean_transcript(""), "");
    }

    #[test]
    fn missing_models_are_errors() {
        let err = WhisperTranscriber::load(Path::new("no/such/ggml-base.en.bin"), true)
            .err()
            .unwrap();
        assert!(err.to_string().contains("not found"), "{err}");
        let err = WhisperTranscriber::open(Path::new("no/such/dir"), WhisperModel::BaseEn, true)
            .err()
            .unwrap();
        assert!(err.to_string().contains("not found"), "{err}");
    }

    #[test]
    fn gpu_listing_does_not_panic() {
        let gpus = gpus();
        let offered = offered_models();
        assert_eq!(offered.contains(&WhisperModel::SmallEn), !gpus.is_empty());
        assert_eq!(offered[0], WhisperModel::BaseEn);
        // whisper.cpp's pick is the first listed GPU (discrete before integrated).
        assert_eq!(whisper_gpu(), gpus.first().map(|g| g.name.clone()));
    }

    #[test]
    fn thread_counts() {
        assert_eq!(threads_for(1), 1);
        assert_eq!(threads_for(2), 1);
        assert_eq!(threads_for(4), 2);
        assert_eq!(threads_for(8), 6);
        assert_eq!(threads_for(12), 8);
        assert_eq!(threads_for(64), 8);
    }
}
