//! The real services: the microphone, Whisper and spoken replies from `voice`, the answerer
//! from `answer`, and [`Live`], which the settings screen uses to change them while the app
//! runs.
//!
//! Data files come from one folder: `--data-dir <dir>` (development: `--data-dir data` from the
//! workspace root) holds `wiki.db`, `models/` and `stage.json`. Without the flag they live in
//! the app data folder (`wikihelp_core::paths`), and `Settings::database_path`, if set, points
//! at the database.
//!
//! The app starts at once: the speech model and the wiki database load on background threads,
//! and their slots say when they are ready. Nothing missing stops the app; a hold shows what is
//! missing instead (see `controller`), and a failed load is tried again on the next hold.
//!
//! A missing speech model is downloaded only into a data folder that exists and holds the wiki
//! database: without the database nothing could be answered anyway, and the first-run setup is
//! step 17. While it downloads, a hold shows "Downloading speech model… N%".
//!
//! Spoken replies (only with `voice.enabled`): `voice::TtsSpeaker` with OpenAI or Piper as the
//! settings say, Piper also as OpenAI's fallback when `fallback_to_piper` is on and Piper is
//! installed. Piper (about 85 MB) is downloaded in the background only for `engine = piper`,
//! under the same rule as the speech model; never just for the fallback. Speech failures go to
//! the console only.
//!
//! Keys: a key saved in Windows Credential Manager comes first, else `ANTHROPIC_API_KEY` /
//! `OPENAI_API_KEY` (see `keystore`). Without the OpenAI key, Piper speaks if it is the
//! fallback and installed.
//!
//! Changes from the settings screen ([`Live`]): other voice settings rebuild the speaker; another
//! Whisper model or "force CPU" loads the model again in a new slot (downloading it first if
//! needed; a download goes on through a "force CPU" change and stops for another model);
//! another microphone reopens the recorder; another database path loads the answerer again. A
//! key saved or removed goes to the running clients; a key saved offline is checked when the
//! settings window next opens. `--tts` and `--data-dir` keep overriding their settings for the
//! run.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::Instant;

use answer::{
    AnswererConfig, ClaudeClient, ClaudeConfig, HttpClaude, StageStore, WikiAnswerer, WikiRetriever,
};
use async_trait::async_trait;
use serde::Serialize;
use tokio::sync::watch;
use voice::{DefaultOutput, OpenAiTts, PiperSpeech, PiperVoice, TtsConfig, TtsSpeaker};
use wikihelp_core::{
    Answerer, AudioClip, Error, Recorder, Result, Settings, Speaker, SpeechEngine, Stage,
    VoiceSettings, WhisperModel, WhisperSettings, paths,
};

use crate::cli::Tts;
use crate::controller::{Services, SpeechModel, error_message};
use crate::gpu_guard::{self, GpuGuard};
use crate::keystore::{self, KeyChecker, KeySource, KeyStore, Mark, Marks, Provider};
use crate::slot::{Load, Slot};
use crate::status::{Line, Tone};

/// The saved game stage, next to the database.
pub const STAGE_FILE: &str = "stage.json";

/// A speech-model load that a newer settings change replaced (never shown: its slot is gone).
const SUPERSEDED: &str = "replaced by a newer speech-model setting";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Where the data files are.
#[derive(Debug, Clone, PartialEq)]
pub struct DataPaths {
    /// The data folder: `--data-dir`, or the app data folder.
    pub dir: PathBuf,
    pub database: PathBuf,
    pub models: PathBuf,
    pub stage: PathBuf,
}

impl DataPaths {
    /// Everything in `dir` (`--data-dir`).
    pub fn in_dir(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
            database: dir.join(paths::DB_FILE),
            models: dir.join(paths::MODELS_DIR),
            stage: dir.join(STAGE_FILE),
        }
    }

    /// The installed app: the app data folder, with the database from settings if set.
    pub fn installed(settings: &Settings, app_data: &Path) -> Self {
        let mut paths = Self::in_dir(app_data);
        if let Some(database) = &settings.database_path {
            paths.database.clone_from(database);
        }
        paths
    }

    /// Whether a missing model (speech recognition, or Piper) may be downloaded: only into a
    /// data folder that exists and with the wiki database present.
    fn may_download(&self) -> bool {
        self.dir.is_dir() && self.database.is_file()
    }
}

type SharedPaths = Arc<RwLock<Result<DataPaths, String>>>;

fn read_paths(paths: &SharedPaths) -> Result<DataPaths, String> {
    paths.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The running services and what the settings screen needs to change them.
pub struct Live {
    services: Arc<Services>,
    claude: Option<Arc<HttpClaude>>,
    openai: Option<Arc<OpenAiTts>>,
    keys: Arc<dyn KeyStore>,
    /// What is known about saved keys not shown to work (persisted, see `keystore::Marks`).
    marks: Marks,
    /// A key saved offline is being checked now (by `Provider::index`).
    checking: [AtomicBool; 2],
    /// Held while a saved key and its mark change together, so a late check never marks a
    /// key that was replaced meanwhile.
    key_update: Mutex<()>,
    /// What `known_key` read from Credential Manager, by `Provider::index`.
    known_keys: Mutex<[Option<KnownKey>; 2]>,
    /// `--data-dir`: overrides the database path for this run.
    data_dir: Option<PathBuf>,
    /// `--tts`: overrides the voice settings for this run.
    tts: Option<Tts>,
    paths: SharedPaths,
    /// The voice settings in use (with `--tts` applied).
    voice: Arc<Mutex<VoiceSettings>>,
    /// Held across reading `voice`, building the speaker and installing it, so the speaker
    /// installed last is always built from the latest voice settings.
    speaker_build: Mutex<()>,
    /// The latest speech-model request (see `spawn_speech`).
    speech_requests: Arc<SpeechRequests>,
    /// One speech-model load at a time: two downloads of one file would collide.
    speech_loading: Arc<Mutex<()>>,
    /// The Whisper settings in use (as saved; the GPU guard may still keep loads on the CPU).
    whisper: Mutex<WhisperSettings>,
    /// Keeps model loads off the GPU after a driver crash (see `gpu_guard`).
    gpu: Arc<GpuGuard>,
    /// What the GPU check found, once Settings asked (for "why on the CPU").
    gpu_support: Mutex<Option<GpuSupport>>,
    piper: Arc<PiperDownload>,
    microphone: Mutex<Line>,
    /// The wiki database build of first-run setup.
    wiki: Arc<WikiBuild>,
}

/// Whether whisper.cpp could use a GPU here (`voice::vulkan_loader_present`, `voice::gpus`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuSupport {
    pub vulkan: bool,
    pub gpus: usize,
}

/// Why the speech model runs on the CPU, for Settings: the user's choice, a GPU crash on
/// record, no Vulkan, or no GPU (`support` is `None` until checked).
pub fn cpu_reason(force_cpu: bool, crash: bool, support: Option<GpuSupport>) -> String {
    if force_cpu {
        return "you chose CPU only".into();
    }
    if crash {
        return gpu_guard::CRASH_NOTE.into();
    }
    match support {
        Some(GpuSupport { vulkan: false, .. }) => {
            "Vulkan isn't installed (a graphics driver update usually adds it)".into()
        }
        Some(GpuSupport { gpus: 0, .. }) => "no usable GPU found".into(),
        Some(_) => "the GPU couldn't run the model".into(),
        None => "checking the GPU…".into(),
    }
}

/// Where the wiki database build of first-run setup stands.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum BuildState {
    Idle,
    Running {
        percent: u8,
        label: &'static str,
    },
    Done {
        pages: usize,
        sections: usize,
        recipes: usize,
        aliases: usize,
        seconds: f64,
    },
    Failed {
        message: String,
    },
    Cancelled,
}

/// The wiki database build: one at a time, cancellable.
pub struct WikiBuild {
    state: Mutex<BuildState>,
    cancel: AtomicBool,
    running: AtomicBool,
}

impl Default for WikiBuild {
    fn default() -> Self {
        Self {
            state: Mutex::new(BuildState::Idle),
            cancel: AtomicBool::new(false),
            running: AtomicBool::new(false),
        }
    }
}

/// What a hold says while the database is being rebuilt.
pub const BUILDING_DATABASE: &str = "The wiki database is being built…";

/// What first-run setup still has to do. Any of them missing opens setup at start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Missing {
    /// No Claude key, saved or in `ANTHROPIC_API_KEY`.
    pub claude_key: bool,
    /// No wiki database file at the path in use.
    pub database: bool,
    /// The selected Whisper model isn't downloaded.
    pub speech_model: bool,
}

impl Missing {
    pub fn any(&self) -> bool {
        self.claude_key || self.database || self.speech_model
    }
}

/// Builds the wiki database `out` from `zim` while the answerer of `services` may have `out`
/// open. Windows can't replace a file that is open, so the answerer (and with it its database
/// connection) is dropped first; holds say the database is being built. However the build
/// ends, `reopen` then puts an answerer back (over the new database, or the old one, which a
/// failed or cancelled build leaves untouched).
///
/// `build` runs the build (`ingest::build_database` in the app). A panic in it is a failed
/// build; the answerer is put back from a drop guard, so that happens whatever goes wrong.
fn build_in_place(
    services: &Services,
    reopen: &dyn Fn() -> Slot<dyn Answerer>,
    build: impl FnOnce() -> Result<ingest::BuildSummary>,
) -> Result<ingest::BuildSummary> {
    /// Puts an answerer back when dropped.
    struct Reopen<'a> {
        services: &'a Services,
        reopen: &'a dyn Fn() -> Slot<dyn Answerer>,
    }
    impl Drop for Reopen<'_> {
        fn drop(&mut self) {
            self.services.set_answerer((self.reopen)());
        }
    }
    services.set_answerer(Slot::failed(BUILDING_DATABASE));
    let _reopen = Reopen { services, reopen };
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(build)).unwrap_or_else(|panic| {
        Err(Error::Other(format!(
            "Internal error while building the wiki database: {}",
            crate::controller::panic_message(panic.as_ref())
        )))
    })
}

/// The build's end, for setup.
fn build_outcome(result: &Result<ingest::BuildSummary>) -> BuildState {
    match result {
        Ok(summary) => BuildState::Done {
            pages: summary.pages,
            sections: summary.sections,
            recipes: summary.recipes,
            aliases: summary.aliases,
            seconds: summary.elapsed.as_secs_f64(),
        },
        Err(Error::Cancelled) => BuildState::Cancelled,
        // `Other` messages are written for the user ("This file isn't the Terraria wiki …").
        Err(e) => BuildState::Failed {
            message: e.to_string(),
        },
    }
}

/// Piper's background download, one at a time.
#[derive(Default)]
struct PiperDownload {
    running: AtomicBool,
    progress: Mutex<Option<String>>,
    error: Mutex<Option<String>>,
}

impl Live {
    /// Starts the real services. `data_dir` is the `--data-dir` folder and `tts` the `--tts`
    /// value, if given; `settings` are the saved settings (without `--tts` applied). Key marks
    /// are kept in `marks` (see `keystore::Marks`).
    pub fn start(
        settings: &Settings,
        data_dir: Option<&Path>,
        tts: Option<Tts>,
        keys: Arc<dyn KeyStore>,
        marks: Marks,
    ) -> Arc<Self> {
        let paths = data_paths(settings, data_dir);
        match &paths {
            Ok(paths) => {
                eprintln!("data: wiki database {}", paths.database.display());
                eprintln!("data: speech models {}", paths.models.display());
                eprintln!("data: saved stage {}", paths.stage.display());
            }
            Err(message) => eprintln!("data: {message}"),
        }
        let env = keystore::process_env;
        let (claude_key, claude_from) = keystore::resolve(&*keys, Provider::Claude, &env);
        let (openai_key, openai_from) = keystore::resolve(&*keys, Provider::OpenAi, &env);
        log_key_source(Provider::Claude, claude_from);
        log_key_source(Provider::OpenAi, openai_from);
        let claude = HttpClaude::new(ClaudeConfig::default(), claude_key)
            .map(Arc::new)
            .map_err(|e| eprintln!("answer: {e}"))
            .ok();
        let openai = OpenAiTts::new(TtsConfig::default(), openai_key)
            .map(Arc::new)
            .map_err(|e| eprintln!("voice: {e}"))
            .ok();
        let (recorder, microphone) = open_recorder(settings.microphone.clone());
        let drivers = gpu_guard::drivers();
        for driver in &drivers {
            eprintln!("gpu: {} (driver {})", driver.adapter, driver.version);
        }
        let gpu = GpuGuard::start(paths.as_ref().ok().map(|p| p.dir.clone()), drivers);
        // Before any voice call that can start Vulkan (none has run yet: the speech model
        // loads below, and Settings lists GPUs only later).
        if gpu.keep_off_gpu() && !gpu_guard::disable_vulkan() {
            eprintln!("gpu: Vulkan couldn't be turned off; model loads stay on the CPU");
        }
        let live = Arc::new(Self {
            // Placeholders, replaced below before anything can use them.
            services: Arc::new(Services::new(
                recorder,
                Slot::loading(),
                Slot::loading(),
                Arc::new(NoSpeaker),
                None,
            )),
            claude,
            openai,
            keys,
            marks,
            checking: Default::default(),
            key_update: Mutex::new(()),
            known_keys: Mutex::default(),
            data_dir: data_dir.map(Path::to_path_buf),
            tts,
            paths: Arc::new(RwLock::new(paths)),
            voice: Arc::new(Mutex::new(effective_voice(&settings.voice, tts))),
            speaker_build: Mutex::new(()),
            speech_requests: Arc::new(watch::Sender::new((0, settings.whisper.model))),
            speech_loading: Arc::new(Mutex::new(())),
            whisper: Mutex::new(settings.whisper.clone()),
            gpu: Arc::new(gpu),
            gpu_support: Mutex::new(None),
            piper: Arc::default(),
            microphone: Mutex::new(microphone),
            wiki: Arc::default(),
        });
        live.services.set_answerer(live.spawn_answerer());
        live.services
            .set_speech(live.spawn_speech(settings.whisper.clone(), false));
        live.rebuild_speaker();
        live
    }

    /// A normal exit: a GPU model load still running did not crash. A database build in
    /// progress is cancelled, and given up to a second to stop and remove its temporary file
    /// (it stops within a fraction of a second).
    pub fn exit(&self) {
        self.gpu.exit();
        if self.building() {
            self.wiki.cancel.store(true, Ordering::SeqCst);
            let started = Instant::now();
            while self.building() && started.elapsed() < std::time::Duration::from_secs(1) {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    }

    pub fn services(&self) -> Arc<Services> {
        Arc::clone(&self.services)
    }

    pub fn data_dir_flag(&self) -> Option<&Path> {
        self.data_dir.as_deref()
    }

    pub fn tts_flag(&self) -> Option<Tts> {
        self.tts
    }

    /// The data paths in use, or why there are none.
    pub fn paths(&self) -> Result<DataPaths, String> {
        read_paths(&self.paths)
    }

    /// The answerer over the database in `paths`, loading in the background.
    fn spawn_answerer(&self) -> Slot<dyn Answerer> {
        let paths = Arc::clone(&self.paths);
        let claude = self.claude.clone();
        Slot::spawn("load-answerer", move |_: &Slot<dyn Answerer>| {
            let paths = read_paths(&paths)?;
            let claude = claude
                .clone()
                .ok_or("Couldn't set up the connection to Claude (see the console).")?;
            open_answerer_with(&paths.database, &paths.stage, claude)
        })
    }

    /// The speech model for `whisper`, loading (and downloading if needed) in the background.
    /// Loads run one at a time, and a newer call replaces an older one: a load waiting to start
    /// never starts, and a download in progress is cancelled if the newer call wants another
    /// model. For the same model (only "force CPU" changed) the download goes on, its progress
    /// shown for the newer call, which then loads it.
    ///
    /// A missing model is downloaded only next to a wiki database (`DataPaths::may_download`),
    /// unless `download_anyway` (setup's "Download", an explicit request).
    fn spawn_speech(&self, whisper: WhisperSettings, download_anyway: bool) -> Slot<SpeechModel> {
        *lock(&self.whisper) = whisper.clone();
        self.speech_requests.send_modify(|(generation, model)| {
            *generation += 1;
            *model = whisper.model;
        });
        let superseded = Superseded {
            requests: Arc::clone(&self.speech_requests),
            generation: self.speech_requests.borrow().0,
            model: whisper.model,
        };
        let paths = Arc::clone(&self.paths);
        let one_at_a_time = Arc::clone(&self.speech_loading);
        let gpu = Arc::clone(&self.gpu);
        // Weak: the services hold this slot, which holds this loader.
        let services = Arc::downgrade(&self.services);
        Slot::spawn("load-speech", move |slot: &Slot<SpeechModel>| {
            let _one = lock(&one_at_a_time);
            if superseded.now() {
                return Err(SUPERSEDED.into());
            }
            let paths = read_paths(&paths)?;
            let progress = |text: Option<String>| {
                slot.set_progress(text.clone());
                // Downloading for a newer call too: holds and Settings show it there.
                if superseded.now()
                    && superseded.same_model()
                    && let Some(services) = services.upgrade()
                {
                    services.speech().set_progress(text);
                }
            };
            let options = LoadOptions {
                superseded: Some(&superseded),
                gpu: Some(&gpu),
                download_anyway,
            };
            load_speech_until(&paths, &whisper, &progress, options)
        })
    }

    /// The speaker for the voice settings in use; `NoSpeaker` when spoken replies are off.
    fn build_speaker(&self, voice: &VoiceSettings) -> Arc<dyn Speaker> {
        let from = self
            .tts
            .map_or_else(String::new, |t| format!(" (from --tts {})", t.name()));
        if !voice.enabled {
            if self.tts.is_some() {
                eprintln!("voice: spoken replies off{from}");
            } else {
                eprintln!("voice: {SPEECH_OFF}");
            }
            return Arc::new(NoSpeaker);
        }
        let Ok(paths) = self.paths() else {
            eprintln!("voice: spoken replies off: no data folder");
            return Arc::new(NoSpeaker);
        };
        let Some(openai) = &self.openai else {
            eprintln!("voice: spoken replies off: no HTTP client");
            return Arc::new(NoSpeaker);
        };
        let piper_installed =
            voice::is_piper_installed(&paths.models, voice.piper_voice.as_deref());
        let plan = plan_speech(voice, &paths, openai.has_key(), piper_installed);
        eprintln!("voice: {}{from}", plan.summary);
        if plan.unspoken {
            eprintln!(
                "voice: no OpenAI key ({}): answers will be shown but not spoken",
                voice::tts::API_KEY_ENV
            );
        } else if plan.fallback_missing {
            eprintln!(
                "voice: the Piper fallback isn't installed, so replies OpenAI can't speak are not \
                 spoken (\"engine\": \"piper\" downloads Piper, about 85 MB)"
            );
        }
        if plan.download_piper {
            self.download_piper_in_background();
        }
        let piper = Arc::new(PiperSpeech::new(
            &paths.models,
            voice.piper_voice.as_deref(),
        ));
        Arc::new(TtsSpeaker::from_settings(
            voice,
            Arc::clone(openai) as Arc<dyn voice::SpeechClient>,
            piper,
            Arc::new(DefaultOutput),
        ))
    }

    /// Builds the speaker again for the voice settings in use (a reply in progress stops).
    /// Callers change `voice` first; holding `speaker_build` from the read to the install means
    /// the last rebuild to finish read the latest settings.
    fn rebuild_speaker(&self) {
        let _one = lock(&self.speaker_build);
        let voice = lock(&self.voice).clone();
        let speaker = self.build_speaker(&voice);
        self.services
            .set_speaker(speaker, voice.enabled.then(|| voice.voice.clone()));
    }

    /// Downloads Piper and the chosen voice on a thread, while `engine = piper` wants one that
    /// isn't installed and the data folder allows downloads; progress for the settings screen
    /// and the console. Does nothing while a download runs: when it ends, the settings in use
    /// then are checked again.
    fn download_piper_in_background(&self) {
        if self.piper.running.swap(true, Ordering::SeqCst) {
            return;
        }
        let (paths, in_use, piper) = (
            Arc::clone(&self.paths),
            Arc::clone(&self.voice),
            Arc::clone(&self.piper),
        );
        let wanted = move || -> Option<(PathBuf, Option<String>)> {
            let chosen = lock(&in_use).clone();
            let paths = read_paths(&paths).ok()?;
            let wants_piper = chosen.enabled && chosen.engine == SpeechEngine::Piper;
            let known = PiperVoice::for_setting(chosen.piper_voice.as_deref()).is_some();
            let installed = voice::is_piper_installed(&paths.models, chosen.piper_voice.as_deref());
            (wants_piper && known && !installed && paths.may_download())
                .then_some((paths.models, chosen.piper_voice))
        };
        let spawned = std::thread::Builder::new()
            .name("download-piper".into())
            .spawn({
                let piper = Arc::clone(&piper);
                move || {
                    loop {
                        while let Some((models, piper_voice)) = wanted() {
                            if !download_piper(&piper, &models, piper_voice.as_deref()) {
                                break;
                            }
                        }
                        piper.running.store(false, Ordering::SeqCst);
                        // A change that came in just now found the download still running.
                        if wanted().is_none() || piper.running.swap(true, Ordering::SeqCst) {
                            break;
                        }
                    }
                }
            });
        if let Err(e) = spawned {
            piper.running.store(false, Ordering::SeqCst);
            eprintln!("voice: couldn't start the Piper download: {e}");
        }
    }

    // --- Changes from the settings screen -------------------------------------------------

    /// New voice settings (as saved; `--tts` still applies). Rebuilds the speaker if what is
    /// in use changes.
    pub fn apply_voice(&self, saved: &VoiceSettings) {
        let voice = effective_voice(saved, self.tts);
        {
            let mut current = lock(&self.voice);
            if *current == voice {
                return;
            }
            *current = voice;
        }
        self.rebuild_speaker();
    }

    /// Another Whisper model, or "force CPU": loads it in a new slot (holds show its progress).
    pub fn apply_whisper(&self, whisper: WhisperSettings) {
        self.services.set_speech(self.spawn_speech(whisper, false));
    }

    /// "Try GPU again" (Settings): forgets the GPU crash on record. Vulkan can't be turned back
    /// on within a process, so the caller restarts WikiHelp; that start uses the GPU again
    /// (guarded as usual).
    pub fn forget_gpu_crash(&self) {
        self.gpu.forget_crash();
    }

    /// Lists GPUs (`f` calls `voice::gpus` / `offered_models`), guarded while it runs: before
    /// any model load has returned, that may be this process's first Vulkan touch. Blocks;
    /// call it off the main thread.
    pub fn listing_gpus<R>(&self, f: impl FnOnce() -> R) -> R {
        let _guarded = self.gpu.before_listing();
        f()
    }

    /// Setup's "Download": the selected speech model, even before the wiki database exists.
    /// Does nothing while it is loading or once loaded.
    pub fn download_speech_model(&self) {
        if matches!(self.services.speech().get(), Load::Failed(_)) {
            let whisper = lock(&self.whisper).clone();
            self.services.set_speech(self.spawn_speech(whisper, true));
        }
    }

    /// The selected speech model's files are on disk.
    pub fn speech_model_downloaded(&self) -> bool {
        let model = lock(&self.whisper).model;
        self.paths()
            .is_ok_and(|p| voice::is_downloaded(&p.models, model))
    }

    /// The model selected now, for setup ("base.en, 148 MB").
    pub fn whisper_model(&self) -> WhisperModel {
        lock(&self.whisper).model
    }

    /// The GPU-crash note while this session keeps off the GPU.
    pub fn gpu_crash_note(&self) -> Option<&'static str> {
        self.gpu_kept_off().then_some(gpu_guard::CRASH_NOTE)
    }

    fn gpu_kept_off(&self) -> bool {
        self.gpu.keep_off_gpu() || gpu_guard::vulkan_disabled()
    }

    /// Records what the GPU check found (Settings runs it off the main thread).
    pub fn set_gpu_support(&self, support: GpuSupport) {
        *lock(&self.gpu_support) = Some(support);
    }

    /// The speech model's status for Settings; on the CPU, with why.
    pub fn speech_line(&self) -> Line {
        let mut line = speech_line(&self.services);
        if let Load::Ready(model) = self.services.speech().get()
            && model.on_cpu
        {
            let reason = cpu_reason(
                lock(&self.whisper).force_cpu,
                self.gpu_kept_off(),
                *lock(&self.gpu_support),
            );
            line.text = format!("Ready, on the CPU: {reason}.");
        }
        line
    }

    // --- First-run setup ------------------------------------------------------------------

    /// What is still missing for WikiHelp to work.
    pub fn missing(&self) -> Missing {
        let claude_key = self.known_key(Provider::Claude).source == KeySource::None;
        let paths = self.paths().ok();
        Missing {
            claude_key,
            database: !paths.as_ref().is_some_and(|p| p.database.is_file()),
            speech_model: !self.speech_model_downloaded(),
        }
    }

    pub fn build_state(&self) -> BuildState {
        lock(&self.wiki.state).clone()
    }

    pub fn cancel_build(&self) {
        self.wiki.cancel.store(true, Ordering::SeqCst);
    }

    /// Builds the wiki database from `zim` into the database path in use, on a thread
    /// (progress in `build_state`). The app's own connection to that file is closed first,
    /// because Windows can't replace a file that is open, and the database is opened again
    /// when the build ends, however it ends. Holds meanwhile say the database is being built.
    pub fn build_wiki(self: &Arc<Self>, zim: PathBuf) -> Result<(), String> {
        let paths = self.paths()?;
        if self.wiki.running.swap(true, Ordering::SeqCst) {
            return Err("The wiki database is already being built.".into());
        }
        self.wiki.cancel.store(false, Ordering::SeqCst);
        *lock(&self.wiki.state) = BuildState::Running {
            percent: 0,
            label: ingest::Phase::Reading.label(),
        };
        let live = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("build-wiki".into())
            .spawn(move || {
                let out = paths.database.clone();
                eprintln!("setup: building {} from {}", out.display(), zim.display());
                let state = &live.wiki.state;
                let report = |p: ingest::Progress| {
                    *lock(state) = BuildState::Running {
                        percent: p.percent(),
                        label: p.phase.label(),
                    };
                };
                // The build is over once the database is put back: a database path changed in
                // Settings from then on reopens it as usual (see `apply_database`).
                let reopen = || {
                    live.wiki.running.store(false, Ordering::SeqCst);
                    live.spawn_answerer()
                };
                let result = build_in_place(&live.services, &reopen, || {
                    ingest::build_database(&zim, &out, &report, &live.wiki.cancel)
                });
                *lock(state) = build_outcome(&result);
                eprintln!("setup: {:?}", lock(state));
                live.wiki_built();
            });
        if let Err(e) = spawned {
            self.wiki.running.store(false, Ordering::SeqCst);
            *lock(&self.wiki.state) = BuildState::Failed {
                message: format!("Couldn't start the build: {e}"),
            };
            return Err(e.to_string());
        }
        Ok(())
    }

    /// After a build, whatever its outcome (the database is open again): give the speech
    /// model and Piper, which wait for a database before downloading, another go.
    fn wiki_built(&self) {
        let speech = self.services.speech();
        if matches!(speech.get(), Load::Failed(_)) {
            speech.retry();
        }
        let voice = lock(&self.voice).clone();
        if voice.enabled && voice.engine == SpeechEngine::Piper {
            self.download_piper_in_background();
        }
    }

    /// A database build is running (Settings keeps the database path as it is meanwhile).
    pub fn building(&self) -> bool {
        self.wiki.running.load(Ordering::SeqCst)
    }

    /// Another microphone: opens it (off the main thread) and records with it from the next
    /// press on.
    pub async fn apply_microphone(&self, microphone: Option<String>) {
        let opened = tauri::async_runtime::spawn_blocking(move || open_recorder(microphone)).await;
        match opened {
            Ok((recorder, line)) => {
                self.services.set_recorder(recorder);
                *lock(&self.microphone) = line;
            }
            Err(e) => {
                *lock(&self.microphone) = Line::new(
                    Tone::Error,
                    format!("Internal error while opening the microphone: {e}"),
                )
            }
        }
    }

    /// Another database path. Returns `false` when `--data-dir` overrides it for this run
    /// (the setting is saved, not used). Otherwise loads the answerer again, and gives the
    /// speech model and Piper, which may have been waiting for a database, another go.
    pub fn apply_database(&self, settings: &Settings) -> bool {
        if self.data_dir.is_some() {
            return false;
        }
        let paths = data_paths(settings, None);
        match &paths {
            Ok(paths) => eprintln!("data: wiki database {}", paths.database.display()),
            Err(message) => eprintln!("data: {message}"),
        }
        *self.paths.write().unwrap_or_else(|e| e.into_inner()) = paths;
        // During a build the database stays closed; the build opens it (at the new path) when
        // it ends.
        if !self.wiki.running.load(Ordering::SeqCst) {
            self.services.set_answerer(self.spawn_answerer());
        }
        let speech = self.services.speech();
        if matches!(speech.get(), Load::Failed(_)) {
            speech.retry();
        }
        let voice = lock(&self.voice).clone();
        if voice.enabled && voice.engine == SpeechEngine::Piper {
            self.download_piper_in_background();
        }
        true
    }

    /// The key status for the settings page: never the key itself, only its masked form.
    pub fn key_status(&self, provider: Provider) -> KeyStatus {
        let known = self.known_key(provider);
        let check = self.key_check(provider);
        KeyStatus {
            provider,
            source: known.source,
            masked: known.masked,
            env_var: provider.env_var(),
            mark: check.mark.filter(|_| known.source == KeySource::Saved),
            checking: check.checking,
            error: known.error,
        }
    }

    /// Where a key comes from and its masked form, read from Credential Manager once and kept
    /// until a key is saved, removed or checked (setup polls twice a second).
    fn known_key(&self, provider: Provider) -> KnownKey {
        let mut cache = lock(&self.known_keys);
        if let Some(known) = &cache[provider.index()] {
            return known.clone();
        }
        let env_set =
            keystore::process_env(provider.env_var()).is_some_and(|k| !k.trim().is_empty());
        let known = match self.keys.get(provider) {
            Ok(Some(key)) => KnownKey {
                source: KeySource::Saved,
                masked: Some(keystore::mask(&key)),
                error: None,
            },
            Ok(None) => KnownKey {
                source: env_or_none(env_set),
                masked: None,
                error: None,
            },
            Err(e) => KnownKey {
                source: env_or_none(env_set),
                masked: None,
                error: Some(format!("Couldn't read the saved key: {e}")),
            },
        };
        cache[provider.index()] = Some(known.clone());
        known
    }

    /// The key saved for `provider` changed: read it again next time.
    fn forget_known_key(&self, provider: Provider) {
        lock(&self.known_keys)[provider.index()] = None;
    }

    /// The mark of a key and whether it is being checked; cheap (no credential store read),
    /// for the page's status poll.
    pub fn key_check(&self, provider: Provider) -> KeyCheck {
        KeyCheck {
            provider,
            mark: self.marks.get(provider),
            checking: self.checking[provider.index()].load(Ordering::Relaxed),
        }
    }

    /// Checks and saves a pasted key; a saved key goes to the running client at once.
    pub async fn save_key(&self, provider: Provider, pasted: &str) -> (String, Tone) {
        let saved = keystore::save_key(provider, pasted, self, &*self.keys).await;
        if let Some(key) = saved.key {
            let _one = lock(&self.key_update);
            self.forget_known_key(provider);
            // Another Save finishing first may have replaced this key already.
            if self.keys.get(provider).ok().flatten().as_ref() == Some(&key) {
                self.marks.set(provider, saved.mark);
                self.use_key(provider, Some(key));
                eprintln!("keys: {provider:?} key saved in Credential Manager");
            }
        }
        (saved.message, saved.tone)
    }

    /// Removes the saved key; the environment variable's key is used instead, if set.
    pub fn remove_key(&self, provider: Provider) -> Result<(), String> {
        let _one = lock(&self.key_update);
        self.keys
            .delete(provider)
            .map_err(|e| format!("Couldn't remove the key: {e}"))?;
        self.forget_known_key(provider);
        self.marks.set(provider, None);
        let (key, source) = keystore::resolve(&*self.keys, provider, &keystore::process_env);
        log_key_source(provider, source);
        self.use_key(provider, key);
        Ok(())
    }

    /// Checks, in the background, each saved key still marked "not checked" (saved while
    /// offline), once per call: the settings window calls it when it opens. The check is the
    /// free "list models" request; the mark is updated with what it says.
    pub fn check_unchecked_keys(self: &Arc<Self>) {
        for provider in Provider::ALL {
            if self.marks.get(provider) != Some(Mark::NotChecked)
                || self.checking[provider.index()].swap(true, Ordering::SeqCst)
            {
                continue;
            }
            let live = Arc::clone(self);
            tauri::async_runtime::spawn(async move {
                live.recheck(provider).await;
                live.checking[provider.index()].store(false, Ordering::SeqCst);
            });
        }
    }

    async fn recheck(&self, provider: Provider) {
        // Reads the store again anyway; so does the next status.
        self.forget_known_key(provider);
        let key = match self.keys.get(provider) {
            Ok(Some(key)) => key,
            // Removed outside WikiHelp: nothing to mark.
            Ok(None) => return self.marks.set(provider, None),
            Err(_) => return,
        };
        let checked = keystore::judge(provider, &self.check(provider, &key).await);
        let mark = keystore::mark_after_check(&checked);
        let _one = lock(&self.key_update);
        // Replaced or removed while it was checked: that key's own Save set its mark.
        if self.keys.get(provider).ok().flatten().as_ref() == Some(&key) {
            eprintln!("keys: {provider:?} key saved offline, checked now: {checked:?}");
            self.marks.set(provider, mark);
        }
    }

    fn use_key(&self, provider: Provider, key: Option<String>) {
        match provider {
            Provider::Claude => {
                if let Some(claude) = &self.claude {
                    claude.set_api_key(key);
                }
            }
            Provider::OpenAi => {
                if let Some(openai) = &self.openai {
                    openai.set_api_key(key);
                }
                // Whether OpenAI can speak decides what Piper is for (see `plan_speech`).
                self.rebuild_speaker();
            }
        }
    }

    // --- Status for the settings screen ---------------------------------------------------

    pub fn microphone_line(&self) -> Line {
        lock(&self.microphone).clone()
    }

    /// What the voice section says about spoken replies as they run now.
    pub fn voice_notes(&self) -> Vec<Line> {
        let voice = lock(&self.voice).clone();
        let mut notes = Vec::new();
        if !voice.enabled {
            return notes;
        }
        let Ok(paths) = self.paths() else {
            return notes;
        };
        let has_key = self.openai.as_ref().is_some_and(|o| o.has_key());
        let installed = voice::is_piper_installed(&paths.models, voice.piper_voice.as_deref());
        let plan = plan_speech(&voice, &paths, has_key, installed);
        let piper_name = voice
            .piper_voice
            .as_deref()
            .unwrap_or(voice::DEFAULT_PIPER_VOICE);
        if PiperVoice::named(piper_name).is_none()
            && (voice.engine == SpeechEngine::Piper || voice.fallback_to_piper)
        {
            notes.push(Line::new(
                Tone::Error,
                format!("WikiHelp doesn't know the Piper voice {piper_name}."),
            ));
        }
        if plan.unspoken {
            notes.push(Line::new(
                Tone::Warning,
                "No OpenAI key and no Piper to take over: answers are shown but not spoken.",
            ));
        } else if plan.fallback_missing {
            notes.push(Line::new(
                Tone::Warning,
                "Piper isn't installed, so it can't speak when OpenAI can't. Choosing Piper as \
                 the engine downloads it (about 85 MB).",
            ));
        }
        if voice.engine == SpeechEngine::Piper && !installed {
            let progress = lock(&self.piper.progress).clone();
            let error = lock(&self.piper.error).clone();
            notes.push(if let Some(progress) = progress {
                Line::new(Tone::Busy, progress)
            } else if let Some(error) = error {
                Line::new(Tone::Error, error)
            } else if !paths.may_download() {
                Line::new(
                    Tone::Warning,
                    "Piper isn't installed. It downloads once the wiki database is found.",
                )
            } else {
                Line::new(Tone::Warning, "Piper isn't installed yet.")
            });
        }
        notes
    }
}

#[async_trait]
impl KeyChecker for Live {
    async fn check(&self, provider: Provider, key: &str) -> Result<()> {
        let unavailable = || Error::Other("The HTTP client couldn't be set up.".into());
        match provider {
            Provider::Claude => {
                let claude = self.claude.as_ref().ok_or_else(unavailable)?;
                claude.check_key(key).await
            }
            Provider::OpenAi => {
                let openai = self.openai.as_ref().ok_or_else(unavailable)?;
                openai.check_key(key).await
            }
        }
    }
}

/// One key as the settings page sees it.
#[derive(Debug, Clone, Serialize)]
pub struct KeyStatus {
    pub provider: Provider,
    pub source: KeySource,
    /// Only for a saved key: `sk-ant-…a1b2`.
    pub masked: Option<String>,
    pub env_var: &'static str,
    /// For a saved key not shown to work: not checked yet, can't be checked, or rejected later.
    pub mark: Option<Mark>,
    /// Being checked now (see `Live::check_unchecked_keys`).
    pub checking: bool,
    pub error: Option<String>,
}

/// What Credential Manager said about a key (see `Live::known_key`).
#[derive(Debug, Clone)]
struct KnownKey {
    source: KeySource,
    /// Only for a saved key.
    masked: Option<String>,
    /// Credential Manager couldn't be read.
    error: Option<String>,
}

/// A key's mark, for the page's status poll (the page shows it only for a saved key).
#[derive(Debug, Clone, Serialize)]
pub struct KeyCheck {
    pub provider: Provider,
    pub mark: Option<Mark>,
    pub checking: bool,
}

fn env_or_none(env_set: bool) -> KeySource {
    if env_set {
        KeySource::Environment
    } else {
        KeySource::None
    }
}

fn log_key_source(provider: Provider, source: KeySource) {
    let name = match provider {
        Provider::Claude => "Claude",
        Provider::OpenAi => "OpenAI",
    };
    let env_var = provider.env_var();
    match source {
        KeySource::Saved => eprintln!("keys: {name} key from Credential Manager"),
        KeySource::Environment => eprintln!("keys: {name} key from {env_var}"),
        KeySource::None => eprintln!("keys: no {name} key (Settings, API keys; or {env_var})"),
    }
}

/// The voice settings in use: the saved ones, with `--tts` applied.
pub fn effective_voice(saved: &VoiceSettings, tts: Option<Tts>) -> VoiceSettings {
    let mut voice = saved.clone();
    if let Some(tts) = tts {
        tts.apply(&mut voice);
    }
    voice
}

/// Downloads Piper for `piper_voice`, with progress in `piper`. `true` if it worked.
fn download_piper(piper: &PiperDownload, models: &Path, piper_voice: Option<&str>) -> bool {
    eprintln!(
        "voice: downloading Piper to {} (about 85 MB)",
        models.display()
    );
    *lock(&piper.error) = None;
    *lock(&piper.progress) = Some("Downloading Piper…".into());
    let mut progress = DownloadProgress::default();
    let result = tauri::async_runtime::block_on(voice::download_piper(
        models,
        piper_voice,
        |done, total| {
            if let Some(percent) = progress.update(done, total) {
                *lock(&piper.progress) = Some(format!("Downloading Piper… {percent}%"));
                if percent % 10 == 0 {
                    eprintln!(
                        "voice: downloading Piper… {percent}% ({} of {} MB)",
                        done / 1_000_000,
                        total / 1_000_000
                    );
                }
            }
        },
    ));
    *lock(&piper.progress) = None;
    match result {
        Ok(()) => {
            eprintln!("voice: Piper is installed");
            true
        }
        Err(e) => {
            eprintln!("voice: couldn't download Piper: {e}");
            *lock(&piper.error) = Some(format!("Couldn't download Piper: {e}"));
            false
        }
    }
}

/// What spoken replies need at start-up.
#[derive(Debug, PartialEq)]
struct SpeechPlan {
    /// For the console: which engine and voice speak.
    summary: String,
    /// Download Piper (engine and voice) now.
    download_piper: bool,
    /// OpenAI speaks with Piper as its fallback, but Piper isn't installed.
    fallback_missing: bool,
    /// OpenAI speaks, without a key and without a Piper fallback that could take over: answers
    /// are shown but not spoken.
    unspoken: bool,
}

const SPEECH_OFF: &str =
    "spoken replies off (Settings, Voice; or \"voice\": {\"enabled\": true} in settings.json)";

/// The plan for spoken replies that are on.
fn plan_speech(
    voice: &VoiceSettings,
    paths: &DataPaths,
    openai_key: bool,
    piper_installed: bool,
) -> SpeechPlan {
    let piper_name = voice
        .piper_voice
        .as_deref()
        .unwrap_or(voice::DEFAULT_PIPER_VOICE);
    let piper_known = PiperVoice::named(piper_name).is_some();
    let piper = |role: &str| {
        let state = if !piper_known {
            " (unknown Piper voice)"
        } else if piper_installed {
            ""
        } else {
            " (not installed)"
        };
        format!("{role}Piper, voice {piper_name}{state}")
    };
    match voice.engine {
        SpeechEngine::Piper => SpeechPlan {
            summary: format!("spoken replies on: {}", piper("")),
            download_piper: piper_known && !piper_installed && paths.may_download(),
            fallback_missing: false,
            unspoken: false,
        },
        SpeechEngine::OpenAi => {
            let mut summary = format!(
                "spoken replies on: OpenAI ({}), voice {}",
                voice::tts::DEFAULT_MODEL,
                voice.voice
            );
            if !openai_key {
                summary.push_str("; no OpenAI key");
            }
            if voice.fallback_to_piper {
                summary.push_str(&format!("; fallback {}", piper("")));
            }
            SpeechPlan {
                summary,
                download_piper: false,
                fallback_missing: voice.fallback_to_piper && !piper_installed,
                unspoken: !openai_key
                    && !(voice.fallback_to_piper && piper_known && piper_installed),
            }
        }
    }
}

fn data_paths(settings: &Settings, data_dir: Option<&Path>) -> Result<DataPaths, String> {
    match data_dir {
        Some(dir) => {
            let dir = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
            if dir.is_dir() {
                Ok(DataPaths::in_dir(&dir))
            } else {
                Err(format!("Data folder not found: {}", dir.display()))
            }
        }
        None => paths::app_data_dir()
            .map(|dir| DataPaths::installed(settings, &dir))
            .ok_or_else(|| "No app data folder; start WikiHelp with --data-dir <folder>.".into()),
    }
}

/// The answerer over the wiki database at `database`, saving the stage to `stage`, with its own
/// Claude client. A missing key is not an error here: questions then fail with
/// `Error::MissingKey`.
#[cfg(test)]
pub fn open_answerer(
    database: &Path,
    stage: &Path,
    claude: ClaudeConfig,
    key: Option<String>,
) -> Result<Arc<dyn Answerer>, String> {
    let claude = HttpClaude::new(claude, key).map_err(|e| e.to_string())?;
    open_answerer_with(database, stage, Arc::new(claude))
}

/// The answerer over the wiki database at `database`, saving the stage to `stage`, asking
/// `claude` (shared, so a key saved in settings reaches it).
fn open_answerer_with(
    database: &Path,
    stage: &Path,
    claude: Arc<dyn ClaudeClient>,
) -> Result<Arc<dyn Answerer>, String> {
    if !database.is_file() {
        return Err(missing_database(database));
    }
    let started = Instant::now();
    let retriever = WikiRetriever::open(database).map_err(|e| match e {
        Error::Database(message) => format!("Couldn't open the wiki database: {message}"),
        other => format!("Couldn't open the wiki database: {other}"),
    })?;
    eprintln!(
        "answer: wiki database ready in {} ms",
        started.elapsed().as_millis()
    );
    let answerer = WikiAnswerer::new(
        Arc::new(retriever),
        claude,
        stage,
        AnswererConfig::default(),
    )
    .map_err(|e| format!("Couldn't read the saved stage {}: {e}", stage.display()))?;
    Ok(Arc::new(answerer))
}

fn missing_database(database: &Path) -> String {
    format!("Wiki database not found: {}", database.display())
}

/// The latest speech-model request: its number and the model it wants.
type SpeechRequests = watch::Sender<(u64, WhisperModel)>;

/// Tells a speech-model load whether a newer request replaced it, and whether that request
/// wants the same model file (then a download in progress is still worth finishing).
struct Superseded {
    requests: Arc<SpeechRequests>,
    generation: u64,
    model: WhisperModel,
}

impl Superseded {
    /// A newer request came: this load must not load the model (the newer one will).
    fn now(&self) -> bool {
        self.requests.borrow().0 != self.generation
    }

    /// The newest request wants this load's model.
    fn same_model(&self) -> bool {
        self.requests.borrow().1 == self.model
    }

    /// Resolves once a newer request wants another model: this download is of no use then.
    async fn other_model_wanted(&self) {
        let mut rx = self.requests.subscribe();
        let _ = rx
            .wait_for(|(generation, model)| *generation != self.generation && *model != self.model)
            .await;
    }
}

/// Downloads the speech model if it is missing (see `DataPaths::may_download`; progress goes to
/// `slot` and the console), then loads it: on the GPU (warmed up there, so the first question
/// is fast) unless forced to the CPU or none is usable; a CPU load has no warm-up.
#[cfg(test)]
fn load_speech(
    paths: &DataPaths,
    whisper: &WhisperSettings,
    slot: &Slot<SpeechModel>,
) -> Result<Arc<SpeechModel>, String> {
    load_speech_until(
        paths,
        whisper,
        &|p| slot.set_progress(p),
        LoadOptions::default(),
    )
}

/// How `load_speech_until` loads.
#[derive(Default, Clone, Copy)]
struct LoadOptions<'a> {
    /// A download is given up (with `SUPERSEDED`) when a newer request wants another model,
    /// and the model is not loaded when any newer request came.
    superseded: Option<&'a Superseded>,
    /// Guards a GPU load, and keeps loads on the CPU after a crash (see `gpu_guard`).
    gpu: Option<&'a GpuGuard>,
    /// Download a missing model even without a wiki database (setup's explicit request).
    download_anyway: bool,
}

/// `load_speech` with download progress going to `progress`.
fn load_speech_until(
    paths: &DataPaths,
    whisper: &WhisperSettings,
    progress: &(dyn Fn(Option<String>) + Sync),
    options: LoadOptions<'_>,
) -> Result<Arc<SpeechModel>, String> {
    let LoadOptions {
        superseded,
        gpu,
        download_anyway,
    } = options;
    let model = whisper.model;
    if !voice::is_downloaded(&paths.models, model) {
        if !paths.may_download() && !download_anyway {
            // The database message is what a hold shows; this one only reaches the console.
            return Err(if paths.database.is_file() {
                format!("Data folder not found: {}", paths.dir.display())
            } else {
                missing_database(&paths.database)
            });
        }
        eprintln!(
            "voice: downloading the {} speech model to {}",
            model.name(),
            paths.models.display()
        );
        let mut percents = DownloadProgress::default();
        let download = voice::download_model(&paths.models, model, |done, total| {
            if let Some(percent) = percents.update(done, total) {
                progress(Some(format!("Downloading speech model… {percent}%")));
                if percent % 10 == 0 {
                    eprintln!(
                        "voice: downloading… {percent}% ({} of {} MB)",
                        done / 1_000_000,
                        total / 1_000_000
                    );
                }
            }
        });
        let downloaded = tauri::async_runtime::block_on(async {
            match superseded {
                Some(superseded) => tokio::select! {
                    result = download => result.map(drop).map_err(|e| e.to_string()),
                    () = superseded.other_model_wanted() => Err(SUPERSEDED.to_string()),
                },
                None => download.await.map(drop).map_err(|e| e.to_string()),
            }
        });
        match downloaded {
            Err(e) if e == SUPERSEDED => {
                eprintln!("voice: {} download stopped: {SUPERSEDED}", model.name());
                return Err(e);
            }
            Err(e) => return Err(format!("Couldn't download the speech model: {e}")),
            Ok(()) => {}
        }
        progress(None);
        eprintln!("voice: download finished");
    }
    // A newer request (e.g. only "force CPU" changed) loads the model itself, now on disk.
    if superseded.is_some_and(Superseded::now) {
        return Err(SUPERSEDED.into());
    }
    let started = Instant::now();
    // After a GPU crash on record the CPU is used, whatever "force CPU" says (left as is).
    let force_cpu = whisper.force_cpu || gpu.is_some_and(GpuGuard::keep_off_gpu);
    // Any load may run graphics-driver code (even a CPU load starts ggml's Vulkan registry):
    // it leaves a marker until it returns (see `gpu_guard`).
    let pending = gpu.map(GpuGuard::before_load);
    let opened = voice::WhisperTranscriber::open(&paths.models, model, force_cpu);
    if let (Ok(transcriber), Some(pending)) = (&opened, pending) {
        pending.worked(matches!(transcriber.backend(), voice::Backend::Gpu(_)));
    }
    let transcriber = opened.map_err(|e| format!("Couldn't load the speech model: {e}"))?;
    let backend = transcriber.backend().to_string();
    eprintln!(
        "voice: {} speech model ready on {backend} in {} ms{}",
        model.name(),
        started.elapsed().as_millis(),
        if transcriber.has_vad() {
            ""
        } else {
            " (without the voice-activity model)"
        }
    );
    Ok(Arc::new(SpeechModel {
        on_cpu: matches!(transcriber.backend(), voice::Backend::Cpu),
        transcriber: Arc::new(transcriber),
        backend,
    }))
}

/// Turns download byte counts into whole percentages.
#[derive(Default)]
struct DownloadProgress {
    last_percent: Option<u64>,
}

impl DownloadProgress {
    /// The percentage done, when it differs from the last one reported.
    fn update(&mut self, done: u64, total: u64) -> Option<u64> {
        let percent = (done * 100).checked_div(total).unwrap_or(100).min(100);
        (self.last_percent != Some(percent)).then(|| {
            self.last_percent = Some(percent);
            percent
        })
    }
}

/// The microphone from settings, or the system default if that one is not there, with a line
/// for the settings screen. Without any microphone, every hold shows why.
fn open_recorder(microphone: Option<String>) -> (Arc<dyn Recorder>, Line) {
    // Off the main thread: cpal sets up COM on the thread that asks, and the main thread's COM
    // belongs to the web view.
    let opened = std::thread::spawn(
        move || match voice::MicRecorder::new(microphone.as_deref()) {
            Err(e) if microphone.is_some() => {
                eprintln!("voice: {e}; using the default microphone");
                voice::MicRecorder::new(None).map(|r| (r, microphone))
            }
            result => result.map(|r| (r, None)),
        },
    )
    .join();
    match opened {
        Ok(Ok((recorder, missing))) => {
            let name = recorder.device_name().to_string();
            eprintln!("voice: microphone {name}");
            let line = match missing {
                Some(wanted) => Line::new(
                    Tone::Warning,
                    format!("{wanted} isn't available; using {name}."),
                ),
                None => Line::new(Tone::Ok, format!("Using {name}.")),
            };
            (Arc::new(recorder), line)
        }
        Ok(Err(e)) => {
            eprintln!("voice: {e}");
            let message = error_message(&e);
            (
                Arc::new(NoMicrophone(message.clone())),
                Line::new(Tone::Error, message),
            )
        }
        Err(_) => {
            let message = "Internal error while opening the microphone".to_string();
            (
                Arc::new(NoMicrophone(message.clone())),
                Line::new(Tone::Error, message),
            )
        }
    }
}

/// Stands in for a microphone that could not be opened: every recording fails with why.
struct NoMicrophone(String);

impl Recorder for NoMicrophone {
    fn start(&self) -> Result<()> {
        Err(Error::Other(self.0.clone()))
    }
    fn stop(&self) -> Result<AudioClip> {
        Err(Error::Other(self.0.clone()))
    }
    fn cancel(&self) {}
}

/// Spoken replies that are off (or can't be set up): says nothing.
pub struct NoSpeaker;

#[async_trait]
impl Speaker for NoSpeaker {
    async fn speak(&self, _text: &str, _voice: &str) -> Result<()> {
        Ok(())
    }
    fn stop(&self) {}
}

/// Where the speech model stands, for the settings screen.
pub fn speech_line(services: &Services) -> Line {
    match services.speech().get() {
        Load::Loading(progress) => Line::new(
            Tone::Busy,
            progress.unwrap_or_else(|| crate::controller::LOADING_SPEECH.into()),
        ),
        Load::Ready(model) => Line::new(Tone::Ok, format!("Ready, on the {}.", model.backend)),
        Load::Failed(message) => Line::new(Tone::Error, message),
    }
}

/// Where the wiki database stands: found, missing, or unusable (with why, e.g. a schema
/// version this build can't read).
pub fn database_line(services: &Services) -> Line {
    match services.answerer().get() {
        Load::Loading(_) => Line::new(Tone::Busy, "Loading…"),
        Load::Ready(_) => Line::new(Tone::Ok, "Found."),
        Load::Failed(message) if message.starts_with("Wiki database not found") => {
            Line::new(Tone::Warning, "Not found.")
        }
        Load::Failed(message) => Line::new(Tone::Error, message),
    }
}

/// The saved stage: from the answerer once it has loaded, else from the stage file.
pub fn stage(services: &Services, stage_file: Option<&Path>) -> Option<Stage> {
    match services.answerer().get() {
        Load::Ready(answerer) => answerer.stage(),
        _ => stage_file
            .filter(|f| f.is_file())
            .and_then(|f| StageStore::open(f).ok())
            .and_then(|store| store.get()),
    }
}

/// Forgets the saved stage ("what next" asks for it again).
pub fn reset_stage(services: &Services, stage_file: Option<&Path>) -> Result<(), String> {
    let result = match services.answerer().get() {
        Load::Ready(answerer) => answerer.set_stage(None),
        _ => match stage_file.filter(|f| f.is_file()) {
            Some(file) => StageStore::open(file).and_then(|store| store.set(None)),
            None => Ok(()),
        },
    };
    result.map_err(|e| format!("Couldn't reset the stage: {e}"))
}

#[cfg(test)]
pub mod tests {
    use rusqlite::{Connection, params};
    use wikihelp_core::schema;

    use super::*;

    /// A fresh, empty folder under the temp dir.
    pub fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wikihelp-app-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A wiki database with the current schema and one page, in `dir`.
    pub fn tiny_database(dir: &Path) -> PathBuf {
        let path = dir.join(paths::DB_FILE);
        let db = Connection::open(&path).unwrap();
        db.execute_batch(schema::SQL).unwrap();
        db.execute(
            "INSERT INTO meta (key, value) VALUES ('schema_version', ?1)",
            params![schema::SCHEMA_VERSION.to_string()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO pages (id, source, path, title, title_norm) VALUES (1, ?1, 'Dungeon', 'Dungeon', ?2)",
            params![schema::SOURCE_TERRARIA, wikihelp_core::normalize_name("Dungeon")],
        )
        .unwrap();
        db.execute(
            "INSERT INTO sections (page_id, ord, title, heading, text) VALUES
                (1, 0, 'Dungeon', '', 'The Dungeon is a biome guarded by Skeletron.')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO sections_fts (sections_fts) VALUES ('rebuild')",
            [],
        )
        .unwrap();
        path
    }

    /// Claude at a closed local port: even with a key, nothing could leave this machine.
    fn no_claude() -> ClaudeConfig {
        ClaudeConfig {
            base_url: closed_port_url(),
            ..ClaudeConfig::default()
        }
    }

    /// `http://127.0.0.1:<port>` for a port that was free a moment ago and that nothing
    /// listens on now (bound, then closed): a request there can't be sent.
    pub fn closed_port_url() -> String {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        format!("http://127.0.0.1:{port}")
    }

    #[test]
    fn data_paths_come_from_the_data_dir_or_the_app_data_folder() {
        let dir = temp_dir("paths");
        let settings = Settings::default();
        let paths = data_paths(&settings, Some(&dir)).unwrap();
        assert_eq!(paths, DataPaths::in_dir(&dir));
        assert_eq!(paths.database, dir.join("wiki.db"));
        assert_eq!(paths.models, dir.join("models"));
        assert_eq!(paths.stage, dir.join("stage.json"));

        // A relative --data-dir is shown as a full path.
        let relative = data_paths(&settings, Some(Path::new("."))).unwrap();
        assert!(relative.database.is_absolute(), "{relative:?}");

        let missing = dir.join("nope");
        assert_eq!(
            data_paths(&settings, Some(&missing)),
            Err(format!("Data folder not found: {}", missing.display()))
        );

        // Installed: app data, unless settings name the database.
        let app_data = Path::new("C:/AppData/WikiHelp/data");
        assert_eq!(
            DataPaths::installed(&settings, app_data),
            DataPaths::in_dir(app_data)
        );
        let custom = Settings {
            database_path: Some("D:/wiki/terraria.db".into()),
            ..Settings::default()
        };
        let paths = DataPaths::installed(&custom, app_data);
        assert_eq!(paths.database, PathBuf::from("D:/wiki/terraria.db"));
        assert_eq!(paths.models, app_data.join("models"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_missing_database_says_where_it_was_looked_for() {
        let dir = temp_dir("no-db");
        let database = dir.join("wiki.db");
        let err = open_answerer(&database, &dir.join("stage.json"), no_claude(), None)
            .err()
            .unwrap();
        assert_eq!(
            err,
            format!("Wiki database not found: {}", database.display())
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_database_that_is_not_one_is_reported() {
        let dir = temp_dir("bad-db");
        let database = dir.join("wiki.db");
        std::fs::write(&database, b"not a database").unwrap();
        let err = open_answerer(&database, &dir.join("stage.json"), no_claude(), None)
            .err()
            .unwrap();
        assert!(
            err.starts_with("Couldn't open the wiki database: "),
            "{err}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_settings_screen_says_found_missing_or_why_the_database_is_unusable() {
        let services = |answerer: Slot<dyn Answerer>| {
            Services::new(
                Arc::new(NoMicrophone("x".into())),
                Slot::loading(),
                answerer,
                Arc::new(NoSpeaker),
                None,
            )
        };
        let dir = temp_dir("db-line");
        let database = tiny_database(&dir);
        // An older schema version: the reason is shown.
        let old = dir.join("old.db");
        std::fs::copy(&database, &old).unwrap();
        Connection::open(&old)
            .unwrap()
            .execute(
                "UPDATE meta SET value = '0' WHERE key = 'schema_version'",
                [],
            )
            .unwrap();
        let err = open_answerer(&old, &dir.join("stage.json"), no_claude(), None)
            .err()
            .unwrap();
        let line = database_line(&services(Slot::failed(err)));
        assert_eq!(line.tone, Tone::Error);
        assert!(line.text.contains("schema version 0"), "{line:?}");

        let missing = open_answerer(&dir.join("none.db"), &dir.join("s.json"), no_claude(), None)
            .err()
            .unwrap();
        assert_eq!(
            database_line(&services(Slot::failed(missing))),
            Line::new(Tone::Warning, "Not found.")
        );
        let found = open_answerer(&database, &dir.join("stage.json"), no_claude(), None).unwrap();
        assert_eq!(
            database_line(&services(Slot::ready(found))),
            Line::new(Tone::Ok, "Found.")
        );
        assert_eq!(database_line(&services(Slot::loading())).tone, Tone::Busy);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_stage_is_read_and_reset_with_or_without_a_loaded_answerer() {
        let dir = temp_dir("stage");
        let file = dir.join("stage.json");
        let saved = Stage {
            label: "Hardmode, post-Plantera".into(),
        };
        StageStore::open(&file)
            .unwrap()
            .set(Some(saved.clone()))
            .unwrap();
        let without = Services::new(
            Arc::new(NoMicrophone("x".into())),
            Slot::loading(),
            Slot::failed("Wiki database not found: x"),
            Arc::new(NoSpeaker),
            None,
        );
        assert_eq!(stage(&without, Some(&file)), Some(saved.clone()));
        reset_stage(&without, Some(&file)).unwrap();
        assert_eq!(stage(&without, Some(&file)), None);
        assert!(!file.exists());
        // Nothing saved, nothing to reset.
        reset_stage(&without, Some(&file)).unwrap();
        assert_eq!(stage(&without, None), None);

        // Loaded: the answerer's own store (and its file).
        let database = tiny_database(&dir);
        let answerer = open_answerer(&database, &file, no_claude(), None).unwrap();
        answerer.set_stage(Some(saved.clone())).unwrap();
        let with = Services::new(
            Arc::new(NoMicrophone("x".into())),
            Slot::loading(),
            Slot::ready(answerer.clone()),
            Arc::new(NoSpeaker),
            None,
        );
        assert_eq!(stage(&with, None), Some(saved));
        reset_stage(&with, None).unwrap();
        assert_eq!(answerer.stage(), None);
        assert!(!file.exists());
        drop((with, answerer)); // closes the database, so Windows lets the folder go
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn the_real_answerer_without_a_key_says_so() {
        let dir = temp_dir("no-key");
        let database = tiny_database(&dir);
        let answerer =
            open_answerer(&database, &dir.join("stage.json"), no_claude(), None).unwrap();
        let err = answerer.ask("where is the dungeon").await.unwrap_err();
        assert!(matches!(err, Error::MissingKey("Claude")), "{err}");
        assert_eq!(error_message(&err), "No Claude API key is set.");
        drop(answerer); // closes the database, so Windows lets the folder go
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tts_overrides_only_what_it_names() {
        let saved = VoiceSettings {
            enabled: false,
            voice: "marin".into(),
            ..VoiceSettings::default()
        };
        assert_eq!(effective_voice(&saved, None), saved);
        let on = effective_voice(&saved, Some(Tts::OpenAi));
        assert!(on.enabled && !on.fallback_to_piper);
        assert_eq!(
            on.voice, "marin",
            "the voice chosen in settings still applies"
        );
    }

    #[test]
    fn piper_is_downloaded_only_for_the_piper_engine_next_to_a_database() {
        let dir = temp_dir("piper-plan");
        let paths = DataPaths::in_dir(&dir);
        let piper = VoiceSettings {
            enabled: true,
            engine: SpeechEngine::Piper,
            ..VoiceSettings::default()
        };
        // No database yet: nothing is downloaded.
        assert!(!plan_speech(&piper, &paths, false, false).download_piper);
        tiny_database(&dir);
        let plan = plan_speech(&piper, &paths, false, false);
        assert!(plan.download_piper);
        assert!(!plan.fallback_missing);
        assert_eq!(
            plan.summary,
            "spoken replies on: Piper, voice en_US-ljspeech-medium (not installed)"
        );
        // Installed already, or a voice WikiHelp doesn't know: nothing to download.
        assert!(!plan_speech(&piper, &paths, false, true).download_piper);
        let unknown = VoiceSettings {
            piper_voice: Some("xx_XX-nobody-low".into()),
            ..piper.clone()
        };
        let plan = plan_speech(&unknown, &paths, false, false);
        assert!(!plan.download_piper);
        assert!(plan.summary.ends_with("(unknown Piper voice)"), "{plan:?}");

        // OpenAI with the Piper fallback: the fallback alone never downloads Piper (85 MB);
        // the console says it is missing.
        let openai = VoiceSettings {
            enabled: true,
            ..VoiceSettings::default()
        };
        let plan = plan_speech(&openai, &paths, false, false);
        assert!(!plan.download_piper);
        assert!(plan.fallback_missing);
        assert_eq!(
            plan.summary,
            "spoken replies on: OpenAI (gpt-4o-mini-tts), voice alloy; no OpenAI key; fallback \
             Piper, voice en_US-ljspeech-medium (not installed)"
        );
        let plan = plan_speech(&openai, &paths, true, true);
        assert!(!plan.fallback_missing);
        assert_eq!(
            plan.summary,
            "spoken replies on: OpenAI (gpt-4o-mini-tts), voice alloy; fallback Piper, voice \
             en_US-ljspeech-medium"
        );
        // Without the fallback, Piper plays no part.
        let alone = VoiceSettings {
            fallback_to_piper: false,
            ..openai
        };
        let plan = plan_speech(&alone, &paths, true, false);
        assert!(!plan.fallback_missing && !plan.download_piper);
        assert!(!plan.summary.contains("Piper"), "{plan:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn openai_without_a_key_or_a_working_fallback_is_shown_but_not_spoken() {
        let paths = DataPaths::in_dir(Path::new("C:/nowhere"));

        // --tts openai: OpenAI only, even with Piper installed.
        let mut only = VoiceSettings::default();
        Tts::OpenAi.apply(&mut only);
        let plan = plan_speech(&only, &paths, false, true);
        assert!(plan.unspoken);
        assert!(!plan.fallback_missing && !plan.download_piper);
        assert!(!plan.summary.contains("Piper"), "{plan:?}");
        assert!(!plan_speech(&only, &paths, true, false).unspoken);

        // The settings default (Piper fallback): unspoken only when Piper can't take over.
        let fallback = VoiceSettings {
            enabled: true,
            ..VoiceSettings::default()
        };
        assert!(plan_speech(&fallback, &paths, false, false).unspoken);
        assert!(!plan_speech(&fallback, &paths, false, true).unspoken);

        // --tts piper needs no OpenAI key.
        let mut piper = VoiceSettings::default();
        Tts::Piper.apply(&mut piper);
        assert!(!plan_speech(&piper, &paths, false, true).unspoken);
    }

    #[test]
    fn download_progress_reports_each_whole_percent_once() {
        let mut p = DownloadProgress::default();
        let reported: Vec<u64> = (0..=10_000)
            .step_by(7)
            .chain([10_000, 10_000])
            .filter_map(|done| p.update(done, 10_000))
            .collect();
        assert_eq!(reported, (0..=100).collect::<Vec<_>>());
        // A zero total (nothing to fetch) counts as done.
        let mut p = DownloadProgress::default();
        assert_eq!(p.update(0, 0), Some(100));
    }

    #[test]
    fn the_model_is_downloaded_only_next_to_a_wiki_database() {
        let dir = temp_dir("may-download");
        let paths = DataPaths::in_dir(&dir);
        assert!(!paths.may_download(), "no database");
        tiny_database(&dir);
        assert!(paths.may_download());
        // A data folder that doesn't exist (the app data folder before first-run setup).
        let mut elsewhere = DataPaths::in_dir(&dir.join("missing"));
        elsewhere.database = paths.database.clone();
        assert!(!elsewhere.may_download());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn without_a_database_a_missing_model_is_not_downloaded() {
        // An empty data folder: nothing could be answered, so nothing is fetched (no network
        // here) and the speech slot reports the missing database.
        let dir = temp_dir("no-download");
        let paths = DataPaths::in_dir(&dir);
        let slot = Slot::loading();
        let err = load_speech(&paths, &WhisperSettings::default(), &slot)
            .err()
            .unwrap();
        assert_eq!(err, missing_database(&paths.database));
        assert!(!paths.models.exists(), "no models folder created");
        assert!(matches!(slot.get(), crate::slot::Load::Loading(None)));

        // The installed layout before first-run setup: no app data folder at all.
        let installed = DataPaths::installed(&Settings::default(), &dir.join("WikiHelp"));
        let err = load_speech(&installed, &WhisperSettings::default(), &slot)
            .err()
            .unwrap();
        assert!(err.starts_with("Wiki database not found: "), "{err}");
        assert!(!dir.join("WikiHelp").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_download_stops_only_when_a_newer_request_wants_another_model() {
        use std::time::Duration;
        let requests = Arc::new(watch::Sender::new((1, WhisperModel::SmallEn)));
        let superseded = Arc::new(Superseded {
            requests: Arc::clone(&requests),
            generation: 1,
            model: WhisperModel::SmallEn,
        });
        assert!(!superseded.now());
        let download = tokio::spawn({
            let superseded = Arc::clone(&superseded);
            async move { superseded.other_model_wanted().await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!download.is_finished());

        // Only "force CPU" changed: same model. The download goes on, its progress is shown
        // for the newer request, and this load won't load the model (the newer one will).
        requests.send_modify(|(g, m)| (*g, *m) = (*g + 1, WhisperModel::SmallEn));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!download.is_finished(), "the same model: keep downloading");
        assert!(superseded.now() && superseded.same_model());

        // Another model: the download stops.
        requests.send_modify(|(g, m)| (*g, *m) = (*g + 1, WhisperModel::BaseEn));
        tokio::time::timeout(Duration::from_secs(5), download)
            .await
            .expect("the download stopped")
            .unwrap();
        assert!(!superseded.same_model());
    }

    #[tokio::test]
    async fn no_speaker_and_no_microphone() {
        assert!(NoSpeaker.speak("hi", "alloy").await.is_ok());
        NoSpeaker.stop();
        let mic = NoMicrophone("audio: no microphone found".into());
        let err = mic.start().unwrap_err();
        assert_eq!(error_message(&err), "audio: no microphone found");
        mic.cancel();
    }

    fn services_with(answerer: Slot<dyn Answerer>) -> Services {
        Services::new(
            Arc::new(NoMicrophone("x".into())),
            Slot::loading(),
            answerer,
            Arc::new(NoSpeaker),
            None,
        )
    }

    fn pages_in(database: &Path) -> Vec<String> {
        let db = Connection::open(database).unwrap();
        let mut stmt = db
            .prepare("SELECT title FROM pages ORDER BY title")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    #[test]
    fn the_database_is_rebuilt_in_place_while_the_app_has_it_open() {
        // Windows can't replace an open file: the build must close the app's connection first.
        let dir = temp_dir("rebuild");
        let database = tiny_database(&dir);
        let stage = dir.join("stage.json");
        let open = || -> Slot<dyn Answerer> {
            Slot::ready(open_answerer(&database, &stage, no_claude(), None).unwrap())
        };
        let services = services_with(open());
        assert_eq!(pages_in(&database), ["Dungeon"]);
        let zim = dir.join("terraria.zim");
        std::fs::write(&zim, crate::test_zim::terraria()).unwrap();

        let during = Mutex::new(Vec::new());
        let report = |p: ingest::Progress| {
            if let Load::Failed(message) = services.answerer().get() {
                lock(&during).push((p.percent(), message));
            }
        };
        let summary = build_in_place(&services, &open, || {
            ingest::build_database(&zim, &database, &report, &AtomicBool::new(false))
        })
        .unwrap();
        assert_eq!(summary.pages, 2);
        assert_eq!(pages_in(&database), ["Broken Hero Sword", "Terra Blade"]);
        // Holds during the build said why; the new database is open now.
        let during = lock(&during).clone();
        assert!(!during.is_empty());
        assert!(during.iter().all(|(_, m)| m == BUILDING_DATABASE));
        assert!(matches!(services.answerer().get(), Load::Ready(_)));
        assert!(matches!(
            build_outcome(&Ok(summary)),
            BuildState::Done {
                pages: 2,
                recipes: 1,
                ..
            }
        ));
        drop(services); // closes the database, so Windows lets the folder go
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_or_cancelled_build_leaves_the_old_database_open() {
        let dir = temp_dir("rebuild-fails");
        let database = tiny_database(&dir);
        let stage = dir.join("stage.json");
        let open = || -> Slot<dyn Answerer> {
            Slot::ready(open_answerer(&database, &stage, no_claude(), None).unwrap())
        };
        let services = services_with(open());

        // Not a ZIM: the message is for the user, as ingest words it.
        let not_zim = dir.join("notes.zim");
        std::fs::write(&not_zim, b"hello").unwrap();
        assert_eq!(
            ingest::check_zim(&not_zim).unwrap_err().to_string(),
            "This file isn't a ZIM file."
        );
        let result = build_in_place(&services, &open, || {
            ingest::build_database(&not_zim, &database, &|_| {}, &AtomicBool::new(false))
        });
        assert_eq!(
            build_outcome(&result.map(|_| unreachable!())),
            BuildState::Failed {
                message: "This file isn't a ZIM file.".into()
            }
        );
        assert_eq!(pages_in(&database), ["Dungeon"], "untouched");
        assert!(matches!(services.answerer().get(), Load::Ready(_)));

        // Cancelled.
        let zim = dir.join("terraria.zim");
        std::fs::write(&zim, crate::test_zim::terraria()).unwrap();
        let result = build_in_place(&services, &open, || {
            ingest::build_database(&zim, &database, &|_| {}, &AtomicBool::new(true))
        });
        assert_eq!(
            build_outcome(&result.map(|_| unreachable!())),
            BuildState::Cancelled
        );
        assert_eq!(pages_in(&database), ["Dungeon"], "untouched");
        assert!(matches!(services.answerer().get(), Load::Ready(_)));
        drop(services);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_panicking_build_is_a_failed_build_and_the_database_is_reopened() {
        let dir = temp_dir("rebuild-panics");
        let database = tiny_database(&dir);
        let stage = dir.join("stage.json");
        let reopened = AtomicBool::new(false);
        let open = || -> Slot<dyn Answerer> {
            reopened.store(true, Ordering::SeqCst);
            Slot::ready(open_answerer(&database, &stage, no_claude(), None).unwrap())
        };
        let services = services_with(open());
        reopened.store(false, Ordering::SeqCst);
        let result = build_in_place(&services, &open, || panic!("parser bug"));
        assert_eq!(
            build_outcome(&result.map(|_| unreachable!())),
            BuildState::Failed {
                message: "Internal error while building the wiki database: parser bug".into()
            }
        );
        assert!(reopened.load(Ordering::SeqCst), "the database is put back");
        assert!(matches!(services.answerer().get(), Load::Ready(_)));
        drop(services);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn settings_says_why_the_speech_model_is_on_the_cpu() {
        let support = |vulkan, gpus| Some(GpuSupport { vulkan, gpus });
        assert_eq!(
            cpu_reason(true, true, support(false, 0)),
            "you chose CPU only"
        );
        assert_eq!(
            cpu_reason(false, true, support(true, 1)),
            gpu_guard::CRASH_NOTE
        );
        assert_eq!(
            cpu_reason(false, false, support(false, 0)),
            "Vulkan isn't installed (a graphics driver update usually adds it)"
        );
        assert_eq!(
            cpu_reason(false, false, support(true, 0)),
            "no usable GPU found"
        );
        assert_eq!(
            cpu_reason(false, false, support(true, 1)),
            "the GPU couldn't run the model"
        );
        assert_eq!(cpu_reason(false, false, None), "checking the GPU…");
    }

    #[test]
    fn missing_means_any_of_the_three() {
        let none = Missing {
            claude_key: false,
            database: false,
            speech_model: false,
        };
        assert!(!none.any());
        for missing in [
            Missing {
                claude_key: true,
                ..none
            },
            Missing {
                database: true,
                ..none
            },
            Missing {
                speech_model: true,
                ..none
            },
        ] {
            assert!(missing.any(), "{missing:?}");
        }
    }
}
