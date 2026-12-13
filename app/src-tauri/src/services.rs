//! The real services: the microphone, Whisper and spoken replies from `voice`, the answerer
//! from `answer`.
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
//! Keys come from `ANTHROPIC_API_KEY` and `OPENAI_API_KEY` for now; the credential store is
//! step 16. Without the OpenAI key, Piper speaks if it is the fallback and installed.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use answer::{AnswererConfig, ClaudeConfig, HttpClaude, WikiAnswerer, WikiRetriever};
use async_trait::async_trait;
use voice::{DefaultOutput, OpenAiTts, PiperSpeech, PiperVoice, TtsConfig, TtsSpeaker};
use wikihelp_core::{
    Answerer, AudioClip, Error, Recorder, Result, Settings, Speaker, SpeechEngine, VoiceSettings,
    WhisperSettings, paths,
};

use crate::controller::{Services, SpeechModel, error_message};
use crate::slot::Slot;

/// The saved game stage, next to the database.
pub const STAGE_FILE: &str = "stage.json";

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

/// Starts the real services. `data_dir` is the `--data-dir` folder, if given.
/// `tts_flag` is the `--tts` value that overrode the voice settings, if any (for the console).
pub fn start(settings: &Settings, data_dir: Option<&Path>, tts_flag: Option<&str>) -> Services {
    let paths = data_paths(settings, data_dir);
    let (speech, answerer) = match &paths {
        Ok(paths) => {
            eprintln!("data: wiki database {}", paths.database.display());
            eprintln!("data: speech models {}", paths.models.display());
            eprintln!("data: saved stage {}", paths.stage.display());
            let answerer = Slot::spawn("load-answerer", {
                let paths = paths.clone();
                move |_: &Slot<dyn Answerer>| {
                    let key = std::env::var(answer::API_KEY_ENV).ok();
                    if key.as_deref().is_none_or(|k| k.trim().is_empty()) {
                        eprintln!(
                            "answer: {} is not set; questions will show \"No Claude API key is \
                             set.\"",
                            answer::API_KEY_ENV
                        );
                    }
                    open_answerer(&paths.database, &paths.stage, ClaudeConfig::default(), key)
                }
            });
            let whisper = settings.whisper.clone();
            let speech = Slot::spawn("load-speech", {
                let paths = paths.clone();
                move |slot: &Slot<SpeechModel>| load_speech(&paths, &whisper, slot)
            });
            (speech, answerer)
        }
        Err(message) => {
            eprintln!("data: {message}");
            (Slot::failed(message.clone()), Slot::failed(message.clone()))
        }
    };
    Services {
        recorder: open_recorder(settings.microphone.clone()),
        speech,
        answerer,
        speaker: open_speaker(&settings.voice, paths.as_ref().ok(), tts_flag),
        voice: settings.voice.enabled.then(|| settings.voice.voice.clone()),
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
    "spoken replies off (\"voice\": {\"enabled\": true} in settings.json turns them on)";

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
                summary.push_str(&format!("; {} is not set", voice::tts::API_KEY_ENV));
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

/// The speaker the voice settings ask for; `NoSpeaker` when spoken replies are off.
/// `tts_flag` is the `--tts` value that set them for this run, if any.
fn open_speaker(
    voice: &VoiceSettings,
    paths: Option<&DataPaths>,
    tts_flag: Option<&str>,
) -> Arc<dyn Speaker> {
    let from = tts_flag.map_or_else(String::new, |t| format!(" (from --tts {t})"));
    if !voice.enabled {
        if tts_flag.is_some() {
            eprintln!("voice: spoken replies off{from}");
        } else {
            eprintln!("voice: {SPEECH_OFF}");
        }
        return Arc::new(NoSpeaker);
    }
    let Some(paths) = paths else {
        eprintln!("voice: spoken replies off: no data folder");
        return Arc::new(NoSpeaker);
    };
    let key = std::env::var(voice::tts::API_KEY_ENV)
        .ok()
        .filter(|k| !k.trim().is_empty());
    let piper_installed = voice::is_piper_installed(&paths.models, voice.piper_voice.as_deref());
    let plan = plan_speech(voice, paths, key.is_some(), piper_installed);
    eprintln!("voice: {}{from}", plan.summary);
    if plan.unspoken {
        eprintln!(
            "voice: {} is not set: answers will be shown but not spoken",
            voice::tts::API_KEY_ENV
        );
    } else if plan.fallback_missing {
        eprintln!(
            "voice: the Piper fallback isn't installed, so replies OpenAI can't speak are not \
             spoken (\"engine\": \"piper\" downloads Piper, about 85 MB)"
        );
    }
    if plan.download_piper {
        download_piper_in_background(paths.models.clone(), voice.piper_voice.clone());
    }
    let openai = match OpenAiTts::new(TtsConfig::default(), key) {
        Ok(openai) => Arc::new(openai),
        Err(e) => {
            eprintln!("voice: spoken replies off: {e}");
            return Arc::new(NoSpeaker);
        }
    };
    let piper = Arc::new(PiperSpeech::new(
        &paths.models,
        voice.piper_voice.as_deref(),
    ));
    Arc::new(TtsSpeaker::from_settings(
        voice,
        openai,
        piper,
        Arc::new(DefaultOutput),
    ))
}

/// Downloads Piper and its voice on a thread, with progress on the console. Replies fail (on
/// the console) until it is done; it is not retried.
fn download_piper_in_background(models: PathBuf, piper_voice: Option<String>) {
    let spawned = std::thread::Builder::new()
        .name("download-piper".into())
        .spawn(move || {
            eprintln!(
                "voice: downloading Piper to {} (about 85 MB)",
                models.display()
            );
            let mut progress = DownloadProgress::default();
            let result = tauri::async_runtime::block_on(voice::download_piper(
                &models,
                piper_voice.as_deref(),
                |done, total| {
                    if let Some(percent) = progress.update(done, total)
                        && percent % 10 == 0
                    {
                        eprintln!(
                            "voice: downloading Piper… {percent}% ({} of {} MB)",
                            done / 1_000_000,
                            total / 1_000_000
                        );
                    }
                },
            ));
            match result {
                Ok(()) => eprintln!("voice: Piper is installed"),
                Err(e) => eprintln!("voice: couldn't download Piper: {e}"),
            }
        });
    if let Err(e) = spawned {
        eprintln!("voice: couldn't start the Piper download: {e}");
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

/// The answerer over the wiki database at `database`, saving the stage to `stage`. A missing
/// key is not an error here: questions then fail with `Error::MissingKey`.
pub fn open_answerer(
    database: &Path,
    stage: &Path,
    claude: ClaudeConfig,
    key: Option<String>,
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
    let claude = HttpClaude::new(claude, key).map_err(|e| e.to_string())?;
    let answerer = WikiAnswerer::new(
        Arc::new(retriever),
        Arc::new(claude),
        stage,
        AnswererConfig::default(),
    )
    .map_err(|e| format!("Couldn't read the saved stage {}: {e}", stage.display()))?;
    Ok(Arc::new(answerer))
}

fn missing_database(database: &Path) -> String {
    format!("Wiki database not found: {}", database.display())
}

/// Downloads the speech model if it is missing (see `DataPaths::may_download`; progress goes to
/// `slot` and the console), then loads it (on the GPU unless forced to the CPU or none is
/// usable) and warms it up.
fn load_speech(
    paths: &DataPaths,
    whisper: &WhisperSettings,
    slot: &Slot<SpeechModel>,
) -> Result<Arc<SpeechModel>, String> {
    let model = whisper.model;
    if !voice::is_downloaded(&paths.models, model) {
        if !paths.may_download() {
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
        let mut progress = DownloadProgress::default();
        let downloaded = tauri::async_runtime::block_on(voice::download_model(
            &paths.models,
            model,
            |done, total| {
                if let Some(percent) = progress.update(done, total) {
                    slot.set_progress(Some(format!("Downloading speech model… {percent}%")));
                    if percent % 10 == 0 {
                        eprintln!(
                            "voice: downloading… {percent}% ({} of {} MB)",
                            done / 1_000_000,
                            total / 1_000_000
                        );
                    }
                }
            },
        ));
        downloaded.map_err(|e| format!("Couldn't download the speech model: {e}"))?;
        slot.set_progress(None);
        eprintln!("voice: download finished");
    }
    let started = Instant::now();
    let transcriber = voice::WhisperTranscriber::open(&paths.models, model, whisper.force_cpu)
        .map_err(|e| format!("Couldn't load the speech model: {e}"))?;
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

/// The microphone from settings, or the system default if that one is not there. Without any
/// microphone, every hold shows why.
fn open_recorder(microphone: Option<String>) -> Arc<dyn Recorder> {
    // Off the main thread: cpal sets up COM on the thread that asks, and the main thread's COM
    // belongs to the web view.
    let opened = std::thread::spawn(
        move || match voice::MicRecorder::new(microphone.as_deref()) {
            Err(e) if microphone.is_some() => {
                eprintln!("voice: {e}; using the default microphone");
                voice::MicRecorder::new(None)
            }
            result => result,
        },
    )
    .join();
    match opened {
        Ok(Ok(recorder)) => {
            eprintln!("voice: microphone {}", recorder.device_name());
            Arc::new(recorder)
        }
        Ok(Err(e)) => {
            eprintln!("voice: {e}");
            Arc::new(NoMicrophone(error_message(&e)))
        }
        Err(_) => Arc::new(NoMicrophone(
            "Internal error while opening the microphone".into(),
        )),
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
            base_url: "http://127.0.0.1:9".into(),
            ..ClaudeConfig::default()
        }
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
            "spoken replies on: OpenAI (gpt-4o-mini-tts), voice alloy; OPENAI_API_KEY is not \
             set; fallback Piper, voice en_US-ljspeech-medium (not installed)"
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
        use crate::cli::Tts;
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
    async fn no_speaker_and_no_microphone() {
        assert!(NoSpeaker.speak("hi", "alloy").await.is_ok());
        NoSpeaker.stop();
        let mic = NoMicrophone("audio: no microphone found".into());
        let err = mic.start().unwrap_err();
        assert_eq!(error_message(&err), "audio: no microphone found");
        mic.cancel();
    }
}
