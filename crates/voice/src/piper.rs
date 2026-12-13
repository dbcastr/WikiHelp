//! Piper, a local neural voice (PLAN "Speech engine"): the alternative to OpenAI and the
//! fallback when OpenAI can't be used.
//!
//! Piper runs as a separate program, `piper.exe`, not linked into WikiHelp. Its phonemizer,
//! espeak-ng, is GPL-3.0: linking it (piper-rs, libpiper, older sherpa-onnx) would put the app
//! under the GPL, while a separate program talking over stdin/stdout does not. The engine is
//! the last Windows build of Piper (rhasspy/piper 2023.11.14-2, MIT source, bundling
//! onnxruntime and espeak-ng), downloaded from its GitHub release on first use, never shipped
//! with the app.
//!
//! Layout in the models folder:
//! - `piper/` — the engine (`piper.exe`, its DLLs and `espeak-ng-data`), 39 MB unpacked.
//! - `piper-voices/<voice>.onnx` and `.onnx.json` — voices, about 63 MB each.
//!
//! Every download is pinned by size and SHA-256 and comes over HTTPS.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdout, Command};
use tokio::task::JoinHandle;
use wikihelp_core::{Error, Result, SpeechEngine};

use crate::models::{download_file, download_file_from};
use crate::tts::{PcmStream, SpeechClient, decode_pcm16};

/// The voice used when settings name none: US English, female, trained on LJ Speech (public
/// domain recordings) for Piper 1.0.
pub const DEFAULT_PIPER_VOICE: &str = "en_US-ljspeech-medium";

/// Engine folder inside the models folder.
const ENGINE_DIR: &str = "piper";
/// Voice folder inside the models folder.
const VOICES_DIR: &str = "piper-voices";

/// rhasspy/piper-voices commit the voice files are pinned to.
const VOICES_REVISION: &str = "787e2bde51f316fdd6727dbe37b765f37c766413";

/// The Piper engine for Windows x64.
const ENGINE_URL: &str =
    "https://github.com/rhasspy/piper/releases/download/2023.11.14-2/piper_windows_amd64.zip";
const ENGINE_ZIP: &str = "piper_windows_amd64.zip";
const ENGINE_ZIP_SIZE: u64 = 22_477_236;
const ENGINE_ZIP_SHA256: &str = "f3c58906402b24f3a96d92145f58acba6d86c9b5db896d207f78dc80811efcea";

/// Longest wait for Piper's next audio. The first wait includes loading the voice, which takes
/// longest on a cold disk.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// A Piper voice WikiHelp can download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PiperVoice {
    /// Name used in settings (`voice.piper_voice`) and file names.
    pub name: &'static str,
    /// For the settings screen.
    pub description: &'static str,
    /// Licence of the recordings the voice was trained on (the voice files are MIT).
    pub data_license: &'static str,
    pub sample_rate: u32,
    /// Folder in the voices repository.
    repo_dir: &'static str,
    model_size: u64,
    model_sha256: &'static str,
    config_size: u64,
    config_sha256: &'static str,
}

/// English voices with recordings anyone may use, trained for Piper 1.0 (the engine's
/// version). Voices with non-commercial or unclear data licences (lessac, ryan, hfc_*, alan,
/// amy) are left out.
pub const PIPER_VOICES: &[PiperVoice] = &[
    PiperVoice {
        name: "en_US-ljspeech-medium",
        description: "US English, female (LJ Speech)",
        data_license: "public domain",
        sample_rate: 22_050,
        repo_dir: "en/en_US/ljspeech/medium",
        model_size: 63_531_379,
        model_sha256: "6f52a751e2349abe7a76735eb09dc1875298c77ea2342ffd2fef79ff81b87f22",
        config_size: 4_972,
        config_sha256: "141d612cc0a95ed7efc1ca936b845c2364967f2e9217c5dbfcf69fc4d6c65860",
    },
    PiperVoice {
        name: "en_US-kristin-medium",
        description: "US English, female (LibriVox)",
        data_license: "public domain",
        sample_rate: 22_050,
        repo_dir: "en/en_US/kristin/medium",
        model_size: 63_531_379,
        model_sha256: "5849957f929cbf720c258f8458692d6103fff2f0e3d3b19c8259474bb06a18d4",
        config_size: 4_968,
        config_sha256: "5681426d4aead22195de70531eeeeddb46493cfaffc5764b2ea3db73428b651c",
    },
    PiperVoice {
        name: "en_US-bryce-medium",
        description: "US English, male",
        data_license: "public domain",
        sample_rate: 22_050,
        repo_dir: "en/en_US/bryce/medium",
        model_size: 63_531_379,
        model_sha256: "dc9caa6c313199ffb5ac698b6e542fa6cba388aeaf2731e25262e33b9810aef1",
        config_size: 4_966,
        config_sha256: "7ceb1bc4af6d4e41b6d1edbb86c67e91e01eaa71f66db4cd0ae92ac704d415be",
    },
    PiperVoice {
        name: "en_US-john-medium",
        description: "US English, male (LibriVox)",
        data_license: "public domain",
        sample_rate: 22_050,
        repo_dir: "en/en_US/john/medium",
        model_size: 63_531_379,
        model_sha256: "789c6c875726e627ddee93d51d8727859abe9c091c3d141591f4b83c2072e988",
        config_size: 4_965,
        config_sha256: "af60f177b6b550f3d7a302720c0fb89e7f94a82b5dca464775ef63b1c69ba09a",
    },
    PiperVoice {
        name: "en_US-norman-medium",
        description: "US English, male (LibriVox)",
        data_license: "public domain",
        sample_rate: 22_050,
        repo_dir: "en/en_US/norman/medium",
        model_size: 63_531_379,
        model_sha256: "b9739443232a80a59c7d18810dd856899bf16a7964725f5ab81ea49b1351cb71",
        config_size: 4_968,
        config_sha256: "6c2db7f558a4a8deb9fe822583c1c5105f6c4e834dd0f9de8ad17a888ee9fe1d",
    },
];

impl PiperVoice {
    /// The voice called `name`, if WikiHelp knows it.
    pub fn named(name: &str) -> Option<&'static Self> {
        PIPER_VOICES.iter().find(|v| v.name == name)
    }

    /// The voice for a settings value (`None`: [`DEFAULT_PIPER_VOICE`]).
    pub fn for_setting(name: Option<&str>) -> Option<&'static Self> {
        Self::named(name.unwrap_or(DEFAULT_PIPER_VOICE))
    }

    fn model_file(&self) -> String {
        format!("{}.onnx", self.name)
    }

    fn config_file(&self) -> String {
        format!("{}.onnx.json", self.name)
    }

    fn url(&self, file: &str) -> String {
        format!(
            "https://huggingface.co/rhasspy/piper-voices/resolve/{VOICES_REVISION}/{}/{file}",
            self.repo_dir
        )
    }

    /// `true` if both voice files are in `models_dir` with the expected sizes.
    pub fn is_downloaded(&self, models_dir: &Path) -> bool {
        let dir = models_dir.join(VOICES_DIR);
        has_size(&dir.join(self.model_file()), self.model_size)
            && has_size(&dir.join(self.config_file()), self.config_size)
    }
}

/// Every voice WikiHelp can download, for the settings screen (next to
/// [`crate::tts::voices`]).
pub fn piper_voices() -> &'static [PiperVoice] {
    PIPER_VOICES
}

/// The voices ready to speak: downloaded, with the engine installed.
pub fn installed_piper_voices(models_dir: &Path) -> Vec<&'static PiperVoice> {
    if !is_engine_installed(models_dir) {
        return Vec::new();
    }
    PIPER_VOICES
        .iter()
        .filter(|v| v.is_downloaded(models_dir))
        .collect()
}

/// `true` if the engine and the voice for a settings value (`None`: the default) are
/// downloaded.
pub fn is_piper_installed(models_dir: &Path, voice: Option<&str>) -> bool {
    is_engine_installed(models_dir)
        && PiperVoice::for_setting(voice).is_some_and(|v| v.is_downloaded(models_dir))
}

fn is_engine_installed(models_dir: &Path) -> bool {
    let engine = models_dir.join(ENGINE_DIR);
    engine.join("piper.exe").is_file() && engine.join("espeak-ng-data").is_dir()
}

fn has_size(path: &Path, size: u64) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.len() == size)
}

/// First-use download: the engine (if missing) and the voice for a settings value (`None`:
/// the default) into `models_dir`. `progress` gets `(bytes so far, total bytes)` over all
/// missing files. Each file is verified (size, SHA-256) before it is used; the engine archive
/// is unpacked and then deleted. Dropping the future cancels the download.
///
/// Errors: `Error::Settings` for an unknown voice, `Error::Offline` if the server cannot be
/// reached, `Error::Api` for an HTTP error status, `Error::Other` for a size or checksum
/// mismatch, `Error::Io` for disk errors.
pub async fn download_piper(
    models_dir: &Path,
    voice: Option<&str>,
    mut progress: impl FnMut(u64, u64) + Send,
) -> Result<()> {
    let voice = PiperVoice::for_setting(voice).ok_or_else(|| unknown_voice(voice))?;
    let voices_dir = models_dir.join(VOICES_DIR);
    let need_engine = !is_engine_installed(models_dir);
    let mut files = Vec::new();
    if !voice.is_downloaded(models_dir) {
        files.push((voice.model_file(), voice.model_size, voice.model_sha256));
        files.push((voice.config_file(), voice.config_size, voice.config_sha256));
    }
    let total =
        files.iter().map(|f| f.1).sum::<u64>() + if need_engine { ENGINE_ZIP_SIZE } else { 0 };
    let mut before = 0;

    if need_engine {
        tokio::fs::create_dir_all(models_dir).await?;
        let zip = models_dir.join(ENGINE_ZIP);
        download_file_from(
            "GitHub",
            ENGINE_URL,
            &zip,
            ENGINE_ZIP_SIZE,
            ENGINE_ZIP_SHA256,
            |done, _| progress(before + done, total),
        )
        .await?;
        before += ENGINE_ZIP_SIZE;
        let dir = models_dir.to_path_buf();
        let unpacked = tokio::task::spawn_blocking(move || install_engine(&zip, &dir))
            .await
            .map_err(|e| Error::Other(format!("unpacking Piper: {e}")))?;
        unpacked?;
    }

    for (file, size, sha256) in files {
        tokio::fs::create_dir_all(&voices_dir).await?;
        download_file(
            &voice.url(&file),
            &voices_dir.join(&file),
            size,
            sha256,
            |done, _| progress(before + done, total),
        )
        .await?;
        before += size;
    }
    Ok(())
}

/// Unpacks the verified engine archive into `<models_dir>/piper` and deletes the archive. The
/// archive is unpacked to a scratch folder first and moved into place, so a half-unpacked
/// engine is never used. Blocking.
fn install_engine(zip: &Path, models_dir: &Path) -> Result<()> {
    let scratch = models_dir.join("piper.unpacking");
    let _ = std::fs::remove_dir_all(&scratch);
    let result = (|| {
        let file = std::fs::File::open(zip)?;
        let mut archive =
            zip::ZipArchive::new(file).map_err(|e| Error::Other(format!("Piper archive: {e}")))?;
        // Entry names are checked: none can land outside `scratch`.
        archive
            .extract(&scratch)
            .map_err(|e| Error::Other(format!("unpacking Piper: {e}")))?;
        let unpacked = scratch.join(ENGINE_DIR);
        if !unpacked.join("piper.exe").is_file() {
            return Err(Error::Other("Piper archive has no piper/piper.exe".into()));
        }
        let engine = models_dir.join(ENGINE_DIR);
        let _ = std::fs::remove_dir_all(&engine);
        std::fs::rename(&unpacked, &engine)?;
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&scratch);
    let _ = std::fs::remove_file(zip);
    result
}

fn unknown_voice(name: Option<&str>) -> Error {
    Error::Settings(format!(
        "unknown Piper voice \"{}\"",
        name.unwrap_or(DEFAULT_PIPER_VOICE)
    ))
}

/// [`SpeechClient`] that runs Piper on this PC. Each reply starts `piper.exe`, which loads the
/// voice and streams raw 16-bit audio sentence by sentence; dropping the stream kills it.
pub struct PiperSpeech {
    models_dir: PathBuf,
    voice_name: String,
    voice: Option<&'static PiperVoice>,
    /// Tests run a stand-in program (with a raw argument string) instead of Piper.
    #[cfg(test)]
    program: Option<(PathBuf, String)>,
}

impl PiperSpeech {
    /// Piper with the voice for a settings value (`None`: [`DEFAULT_PIPER_VOICE`]) from
    /// `models_dir`. Never fails: a missing engine or voice is reported when speaking, and
    /// [`SpeechClient::is_available`] is `false` until [`download_piper`] has run.
    pub fn new(models_dir: &Path, voice: Option<&str>) -> Self {
        Self {
            models_dir: models_dir.to_path_buf(),
            voice_name: voice.unwrap_or(DEFAULT_PIPER_VOICE).to_owned(),
            voice: PiperVoice::for_setting(voice),
            #[cfg(test)]
            program: None,
        }
    }

    /// The voice this client speaks with.
    pub fn voice_name(&self) -> &str {
        &self.voice_name
    }

    /// `true` if the engine and this voice are downloaded.
    pub fn is_installed(&self) -> bool {
        #[cfg(test)]
        if self.program.is_some() {
            return true;
        }
        is_engine_installed(&self.models_dir)
            && self
                .voice
                .is_some_and(|v| v.is_downloaded(&self.models_dir))
    }

    /// The command that starts Piper. It runs in the models folder with relative paths, so a
    /// user folder with non-ASCII characters never reaches Piper's narrow-character arguments.
    fn command(&self, voice: &PiperVoice) -> Command {
        #[cfg(test)]
        if let Some((program, args)) = &self.program {
            let mut cmd = Command::new(program);
            #[cfg(windows)]
            cmd.raw_arg(args);
            #[cfg(not(windows))]
            cmd.args(args.split_whitespace());
            return cmd;
        }
        let mut cmd = Command::new(self.models_dir.join(ENGINE_DIR).join("piper.exe"));
        cmd.current_dir(&self.models_dir)
            .arg("--model")
            .arg(format!("{VOICES_DIR}/{}", voice.model_file()))
            .arg("--espeak_data")
            .arg(format!("{ENGINE_DIR}/espeak-ng-data"))
            .arg("--output-raw");
        cmd
    }
}

/// Piper reads one utterance per line: blank lines and carriage returns are dropped.
fn input_lines(text: &str) -> String {
    let mut input: String = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    input.push('\n');
    input
}

#[async_trait]
impl SpeechClient for PiperSpeech {
    fn engine(&self) -> SpeechEngine {
        SpeechEngine::Piper
    }

    fn is_available(&self) -> bool {
        self.is_installed()
    }

    fn sample_rate(&self) -> u32 {
        self.voice.map_or(22_050, |v| v.sample_rate)
    }

    /// One process per reply, so any length works.
    fn max_input_chars(&self) -> usize {
        usize::MAX
    }

    /// Speaks `text` with this client's Piper voice; `voice` (the OpenAI voice name) is
    /// ignored. Fails with `Error::Audio` if Piper is not installed or cannot start.
    async fn synthesize(&self, text: &str, _voice: &str) -> Result<Box<dyn PcmStream>> {
        let voice = self
            .voice
            .ok_or_else(|| unknown_voice(Some(&self.voice_name)))?;
        if !self.is_installed() {
            return Err(Error::Audio(format!(
                "the Piper voice {} is not downloaded",
                voice.name
            )));
        }
        // Unit tests only ever run stand-ins: the downloaded piper.exe is run by the user alone
        // (tests/piper.rs, ignored).
        #[cfg(test)]
        if self.program.is_none() {
            return Err(Error::Audio("unit tests never start the real Piper".into()));
        }
        let mut cmd = self.command(voice);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            // No console window flashing up over the game.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| Error::Audio(format!("cannot start Piper: {e}")))?;
        // End Piper with WikiHelp even if it quits through process::exit or crashes.
        #[cfg(windows)]
        if let (Some(job), Some(process)) = (crate::job::children(), child.raw_handle())
            && let Err(e) = job.assign(process)
        {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| {
                eprintln!("voice: Piper may outlive WikiHelp on a crash (job object: {e})");
            });
        }

        // Write the text in the background (a long answer could fill the pipe before Piper
        // reads it), then close stdin so Piper ends after the last line.
        let mut stdin = child.stdin.take().expect("stdin is piped");
        let input = input_lines(text);
        let writer = tokio::spawn(async move {
            let _ = stdin.write_all(input.as_bytes()).await;
            let _ = stdin.shutdown().await;
        });
        // Keep the end of Piper's log for error messages; reading it also keeps Piper from
        // blocking on a full stderr pipe.
        let mut stderr = child.stderr.take().expect("stderr is piped");
        let log = tokio::spawn(async move {
            let mut all = Vec::new();
            let _ = stderr.read_to_end(&mut all).await;
            let text = String::from_utf8_lossy(&all);
            let tail: Vec<&str> = text.lines().rev().take(3).collect();
            tail.into_iter().rev().collect::<Vec<_>>().join(" | ")
        });
        let stdout = child.stdout.take().expect("stdout is piped");
        Ok(Box::new(PiperStream {
            child,
            stdout,
            carry: None,
            buf: vec![0; 16 * 1024],
            got_audio: false,
            writer,
            log: Some(log),
        }))
    }
}

/// Audio streaming out of a running Piper process.
struct PiperStream {
    child: Child,
    stdout: ChildStdout,
    carry: Option<u8>,
    buf: Vec<u8>,
    got_audio: bool,
    writer: JoinHandle<()>,
    log: Option<JoinHandle<String>>,
}

impl PiperStream {
    async fn log_tail(&mut self) -> String {
        match self.log.take() {
            Some(log) => tokio::time::timeout(Duration::from_secs(2), log)
                .await
                .ok()
                .and_then(|r| r.ok())
                .unwrap_or_default(),
            None => String::new(),
        }
    }
}

#[async_trait]
impl PcmStream for PiperStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<i16>>> {
        loop {
            let n = tokio::time::timeout(READ_TIMEOUT, self.stdout.read(&mut self.buf))
                .await
                .map_err(|_| Error::Audio("Piper stopped responding".into()))?
                .map_err(|e| Error::Audio(format!("reading from Piper: {e}")))?;
            if n == 0 {
                let status = self
                    .child
                    .wait()
                    .await
                    .map_err(|e| Error::Audio(format!("Piper: {e}")))?;
                if !status.success() {
                    let log = self.log_tail().await;
                    if !self.got_audio {
                        return Err(Error::Audio(format!("Piper failed ({status}): {log}")));
                    }
                    // It spoke and closed its output cleanly: keep the speech, note the exit.
                    eprintln!("voice: Piper exited with {status} after speaking: {log}");
                }
                return Ok(None);
            }
            let samples = decode_pcm16(&mut self.carry, &self.buf[..n]);
            if !samples.is_empty() {
                self.got_audio = true;
                return Ok(Some(samples));
            }
        }
    }
}

impl Drop for PiperStream {
    fn drop(&mut self) {
        // The child is killed by `kill_on_drop`; the helper tasks end with it.
        self.writer.abort();
        if let Some(log) = &self.log {
            log.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("voice-piper-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Piper stood in for by `cmd.exe` running `script`.
    fn fake_piper(dir: &Path, script: &str) -> PiperSpeech {
        let mut p = PiperSpeech::new(dir, None);
        p.program = Some((PathBuf::from("cmd.exe"), format!("/D /C \"{script}\"")));
        p
    }

    async fn read_all(mut stream: Box<dyn PcmStream>) -> Result<Vec<i16>> {
        let mut all = Vec::new();
        while let Some(chunk) = stream.next_chunk().await? {
            all.extend(chunk);
        }
        Ok(all)
    }

    #[test]
    fn voices_are_pinned_and_redistributable() {
        assert!(PiperVoice::named(DEFAULT_PIPER_VOICE).is_some());
        assert_eq!(
            PiperVoice::for_setting(None).unwrap().name,
            DEFAULT_PIPER_VOICE
        );
        assert!(PiperVoice::for_setting(Some("en_US-lessac-medium")).is_none());
        for v in piper_voices() {
            assert_eq!(v.model_sha256.len(), 64);
            assert_eq!(v.config_sha256.len(), 64);
            assert!(v.model_size > 10_000_000 && v.config_size > 1_000);
            assert!(
                ["public domain", "CC0"].contains(&v.data_license),
                "{}",
                v.name
            );
            let url = v.url(&v.model_file());
            assert!(url.starts_with("https://huggingface.co/rhasspy/piper-voices/resolve/"));
            assert!(
                url.contains(VOICES_REVISION) && url.ends_with(".onnx"),
                "{url}"
            );
            assert!(v.name.starts_with("en_"));
        }
        assert!(ENGINE_URL.starts_with("https://github.com/rhasspy/piper/releases/download/"));
        assert_eq!(ENGINE_ZIP_SHA256.len(), 64);
    }

    #[test]
    fn nothing_is_installed_in_an_empty_folder() {
        let dir = temp_dir("empty");
        assert!(installed_piper_voices(&dir).is_empty());
        assert!(!is_piper_installed(&dir, None));
        let p = PiperSpeech::new(&dir, Some("en_US-kristin-medium"));
        assert!(!p.is_available());
        assert_eq!(p.voice_name(), "en_US-kristin-medium");
        assert_eq!(p.engine(), SpeechEngine::Piper);
        assert_eq!(p.sample_rate(), 22_050);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn missing_or_unknown_voice_is_an_error() {
        let dir = temp_dir("missing");
        let err = PiperSpeech::new(&dir, None)
            .synthesize("Hi.", "alloy")
            .await
            .err()
            .unwrap();
        assert!(err.to_string().contains("not downloaded"), "{err}");
        let err = PiperSpeech::new(&dir, Some("nobody"))
            .synthesize("Hi.", "alloy")
            .await
            .err()
            .unwrap();
        assert!(matches!(err, Error::Settings(_)), "{err:?}");
        let err = download_piper(&dir, Some("nobody"), |_, _| {})
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown Piper voice"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn engine_archive_is_unpacked_into_place() {
        let dir = temp_dir("unpack");
        let zip_path = dir.join(ENGINE_ZIP);
        {
            let mut w = zip::ZipWriter::new(std::fs::File::create(&zip_path).unwrap());
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            w.add_directory("piper/espeak-ng-data/", opts).unwrap();
            w.start_file("piper/espeak-ng-data/en_dict", opts).unwrap();
            w.write_all(b"dict").unwrap();
            w.start_file("piper/piper.exe", opts).unwrap();
            w.write_all(b"MZ").unwrap();
            w.finish().unwrap();
        }
        install_engine(&zip_path, &dir).unwrap();
        assert!(is_engine_installed(&dir));
        assert!(!zip_path.exists(), "archive deleted");
        assert!(!dir.join("piper.unpacking").exists());

        // An archive without the program leaves no engine behind.
        let bad = dir.join("bad.zip");
        {
            let mut w = zip::ZipWriter::new(std::fs::File::create(&bad).unwrap());
            w.start_file("readme.txt", zip::write::SimpleFileOptions::default())
                .unwrap();
            w.finish().unwrap();
        }
        let other = temp_dir("unpack-bad");
        assert!(install_engine(&bad, &other).is_err());
        assert!(!is_engine_installed(&other));
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&other).unwrap();
    }

    #[test]
    fn input_is_one_utterance_per_line() {
        assert_eq!(
            input_lines("Ingredients:\r\n- Terra Blade\n\n  - Meowmere  \n"),
            "Ingredients:\n- Terra Blade\n- Meowmere\n"
        );
        assert_eq!(input_lines("Hi."), "Hi.\n");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn streams_raw_audio_from_the_process() {
        // `type` copies a file of raw 16-bit samples to stdout, as `piper --output-raw` does.
        // Printable bytes only: `type` is a text command (it may stop at Ctrl-Z).
        let dir = temp_dir("stream");
        let samples: Vec<i16> = (0..20_001u32)
            .map(|i| i16::from_le_bytes([0x20 + (i % 95) as u8, 0x21 + (i / 95 % 90) as u8]))
            .collect();
        let raw: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let file = dir.join("speech.raw");
        std::fs::write(&file, raw).unwrap();
        let p = fake_piper(&dir, &format!("type \"{}\"", file.display()));
        let stream = p.synthesize("Hello there.", "alloy").await.unwrap();
        assert_eq!(read_all(stream).await.unwrap(), samples);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn speech_before_a_failing_exit_is_kept() {
        let dir = temp_dir("fail-late");
        let samples: Vec<i16> = (0..1_000u32)
            .map(|i| i16::from_le_bytes([0x30 + (i % 60) as u8, 0x40]))
            .collect();
        let raw: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let file = dir.join("speech.raw");
        std::fs::write(&file, raw).unwrap();
        let p = fake_piper(&dir, &format!("type \"{}\" & exit /b 3", file.display()));
        let stream = p.synthesize("Hello.", "alloy").await.unwrap();
        assert_eq!(read_all(stream).await.unwrap(), samples);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A child in a kill-on-close job ends when the job's handle closes, as Piper does when
    /// WikiHelp exits by `process::exit` or crashes (Windows closes the process-wide job).
    #[cfg(windows)]
    #[tokio::test]
    async fn a_closed_job_kills_its_processes() {
        // `set /p` waits for a line on stdin, which stays open: it would run forever.
        let waiter = || {
            Command::new("cmd.exe")
                .raw_arg("/D /C \"set /p x=\"")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .unwrap()
        };
        let job = crate::job::Job::new().unwrap();
        let mut in_job = waiter();
        job.assign(in_job.raw_handle().unwrap()).unwrap();
        // The control: the same program outside the job.
        let mut outside = waiter();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(in_job.try_wait().unwrap().is_none(), "still waiting");

        // Windows ends the job's processes (with exit code 0) when its last handle closes.
        drop(job);
        tokio::time::timeout(Duration::from_secs(5), in_job.wait())
            .await
            .expect("killed when the job closed")
            .unwrap();
        assert!(
            outside.try_wait().unwrap().is_none(),
            "only the job's process ended"
        );
        outside.kill().await.unwrap();
        // The process-wide job exists too.
        assert!(crate::job::children().is_some());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_failing_process_reports_its_log() {
        let dir = temp_dir("fail");
        let p = fake_piper(&dir, "echo Unable to load model 1>&2 & exit /b 3");
        let stream = p.synthesize("Hello.", "alloy").await.unwrap();
        let err = read_all(stream).await.unwrap_err().to_string();
        assert!(err.contains("Piper failed"), "{err}");
        assert!(err.contains("Unable to load model"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
