//! Transcription checks against the synthesized fixtures in tests/fixtures (PLAN step 13).
//!
//! Needs the models in `data/models/` (`cargo run -p voice --example fetch_model`); every test
//! here skips with a message when they are missing. Override the folder with
//! `WIKIHELP_MODELS`. Print the transcripts with `-- --nocapture`.

mod common;

use std::path::Path;
use std::sync::OnceLock;

use common::{contains_name, models_dir, read_wav};
use voice::{Backend, ModelFile, WhisperTranscriber};
use wikihelp_core::{AudioClip, Transcriber, WHISPER_SAMPLE_RATE, WhisperModel};

/// One transcriber per backend, shared by the tests (loading takes a few hundred ms).
fn transcriber(force_cpu: bool) -> Option<&'static WhisperTranscriber> {
    static GPU: OnceLock<Option<WhisperTranscriber>> = OnceLock::new();
    static CPU: OnceLock<Option<WhisperTranscriber>> = OnceLock::new();
    let cell = if force_cpu { &CPU } else { &GPU };
    cell.get_or_init(|| {
        voice::silence_native_logs();
        let dir = models_dir()?;
        let t =
            WhisperTranscriber::open(&dir, WhisperModel::BaseEn, force_cpu).expect("models load");
        assert!(t.has_vad());
        Some(t)
    })
    .as_ref()
}

struct Fixture {
    name: String,
    expected: String,
    /// `false` for names marked "?" in phrases.txt: reported, not required.
    required: bool,
    clip: AudioClip,
}

fn fixtures() -> Vec<Fixture> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let manifest = std::fs::read_to_string(dir.join("phrases.txt")).unwrap();
    manifest
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .map(|line| {
            let parts: Vec<&str> = line.split('|').map(str::trim).collect();
            let (required, expected) = match parts[3].strip_prefix('?') {
                Some(name) => (false, name.trim()),
                None => (true, parts[3]),
            };
            Fixture {
                name: parts[0].to_string(),
                expected: expected.to_string(),
                required,
                clip: read_wav(&dir.join(format!("{}.wav", parts[0]))),
            }
        })
        .collect()
}

fn check_fixtures(t: &WhisperTranscriber, only: Option<&[&str]>) {
    let mut missed = Vec::new();
    for f in fixtures() {
        if only.is_some_and(|names| !names.contains(&f.name.as_str())) {
            continue;
        }
        let plain = t.transcribe_samples(&f.clip.samples, false).unwrap();
        let text = t.transcribe(&f.clip).unwrap();
        let ok = contains_name(&text, &f.expected);
        println!(
            "{:16} {} | with vocabulary: {text:42} | without: {plain}",
            f.name,
            if ok { "ok  " } else { "MISS" }
        );
        if f.required && !ok {
            missed.push(format!("{}: \"{text}\" lacks {}", f.name, f.expected));
        }
    }
    assert!(
        missed.is_empty(),
        "missed names on {}:\n{}",
        t.backend(),
        missed.join("\n")
    );
}

fn clip(samples: Vec<f32>) -> AudioClip {
    AudioClip {
        samples,
        sample_rate: WHISPER_SAMPLE_RATE,
    }
}

/// Uniform noise in `[-amplitude, amplitude]`, deterministic.
fn noise(amplitude: f32, seconds: f32) -> Vec<f32> {
    let mut seed = 7u32;
    (0..(WHISPER_SAMPLE_RATE as f32 * seconds) as usize)
        .map(|_| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((seed >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0) * amplitude
        })
        .collect()
}

/// `samples` scaled so the loudest 20 ms window (the level the silence gate reads) is at `dbfs`.
fn scaled_to(samples: &[f32], dbfs: f32) -> Vec<f32> {
    let gain = 10f32.powf(dbfs / 20.0) / voice::audio::peak_window_rms(samples);
    samples.iter().map(|s| s * gain).collect()
}

#[test]
fn quiet_speech_transcribes() {
    // Normal speech on the user's headset measured -33 dBFS in its loudest 20 ms. At -45 dBFS a
    // speaker is 12 dB quieter; at -50 dBFS the clip is below the old -46 dBFS gate and passes
    // only because, with the voice-activity model to reject noise, the gate is now -54 dBFS.
    let Some(t) = transcriber(false) else { return };
    assert_eq!(t.silence_gate(), voice::audio::SILENCE_RMS);
    let quiet: &[&str] = &["zenith", "plantera", "eye_of_cthulhu", "duke_fishron"];
    for f in fixtures()
        .into_iter()
        .filter(|f| quiet.contains(&f.name.as_str()))
    {
        for dbfs in [-45.0, -50.0] {
            let samples = scaled_to(&f.clip.samples, dbfs);
            assert_eq!(
                voice::audio::is_silent(&samples, voice::audio::SILENCE_RMS_WITHOUT_VAD),
                dbfs < -46.0
            );
            let text = t.transcribe(&clip(samples)).unwrap();
            println!("{:16} at {dbfs} dBFS: {text}", f.name);
            assert!(
                contains_name(&text, &f.expected),
                "{} at {dbfs} dBFS: \"{text}\" lacks {}",
                f.name,
                f.expected
            );
        }
    }
}

#[test]
fn terraria_names_transcribe_with_vocabulary() {
    let Some(t) = transcriber(false) else { return };
    println!("backend: {}", t.backend());
    check_fixtures(t, None);
}

#[test]
fn forced_cpu_works() {
    let Some(t) = transcriber(true) else { return };
    assert_eq!(t.backend(), &Backend::Cpu);
    // A subset: the CPU takes over a second per clip.
    check_fixtures(
        t,
        Some(&["zenith", "eye_of_cthulhu", "deerclops", "duke_fishron"]),
    );
}

#[test]
fn other_sample_rates_are_resampled() {
    let Some(t) = transcriber(false) else { return };
    let f = fixtures().into_iter().find(|f| f.name == "zenith").unwrap();
    let samples = voice::audio::resample(f.clip.samples, WHISPER_SAMPLE_RATE, 44_100).unwrap();
    let clip = AudioClip {
        samples,
        sample_rate: 44_100,
    };
    let text = t.transcribe(&clip).unwrap();
    assert!(contains_name(&text, "Zenith"), "{text}");
}

#[test]
fn silence_gives_an_empty_transcript() {
    let Some(t) = transcriber(false) else { return };
    assert_eq!(t.transcribe(&clip(vec![0.0; 32_000])).unwrap(), "");
    // Room hiss around -55 dBFS.
    assert_eq!(t.transcribe(&clip(noise(0.003, 2.0))).unwrap(), "");
    // An empty clip (released before any audio arrived) is silence too.
    assert_eq!(t.transcribe(&AudioClip::default()).unwrap(), "");
}

#[test]
fn noise_gives_an_empty_transcript() {
    // Without the voice-activity model Whisper hears "you" in all of these, and "Power Cell,"
    // or "Star Wars" with the vocabulary prompt.
    let Some(t) = transcriber(false) else { return };
    let hum: Vec<f32> = (0..32_000)
        .map(|i| 0.05 * (i as f32 * 100.0 * std::f32::consts::TAU / 16_000.0).sin())
        .collect();
    let mut clicks = vec![0.0f32; 32_000];
    for start in (0..clicks.len()).step_by(2_000) {
        for (j, s) in clicks[start..start + 40].iter_mut().enumerate() {
            *s = if j % 2 == 0 { 0.3 } else { -0.3 };
        }
    }
    for (name, samples) in [
        ("fan noise", noise(0.02, 1.5)),
        ("loud noise", noise(0.05, 2.0)),
        ("short burst", noise(0.1, 0.4)),
        ("mains hum", hum),
        ("key clicks", clicks),
    ] {
        // Loud enough for even the strict gate: only the voice-activity model stops these.
        assert!(
            !voice::audio::is_silent(&samples, voice::audio::SILENCE_RMS_WITHOUT_VAD),
            "{name} passes the level check"
        );
        assert_eq!(t.transcribe(&clip(samples)).unwrap(), "", "{name}");
    }
}

#[test]
fn opens_without_the_vad_model() {
    let Some(dir) = models_dir() else { return };
    voice::silence_native_logs();
    // A models folder holding base.en only (hard-linked, so nothing is copied).
    let lone = std::env::temp_dir().join(format!("voice-no-vad-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&lone);
    std::fs::create_dir_all(&lone).unwrap();
    let file = ModelFile::for_model(WhisperModel::BaseEn);
    if std::fs::hard_link(file.path(&dir), file.path(&lone)).is_err() {
        std::fs::copy(file.path(&dir), file.path(&lone)).unwrap();
    }

    let t = WhisperTranscriber::open(&lone, WhisperModel::BaseEn, false).expect("opens");
    assert!(!t.has_vad());
    let zenith = read_wav(&common::fixture_path("zenith.wav"));
    let text = t.transcribe(&zenith).unwrap();
    assert!(contains_name(&text, "Zenith"), "{text}");
    // Only the silence check is left, and it keeps the strict -46 dBFS gate: nothing else
    // would stop room noise.
    assert_eq!(t.silence_gate(), voice::audio::SILENCE_RMS_WITHOUT_VAD);
    assert_eq!(t.transcribe(&AudioClip::default()).unwrap(), "");
    let quiet = scaled_to(&zenith.samples, -50.0);
    assert_eq!(t.transcribe(&clip(quiet)).unwrap(), "");
    drop(t);
    std::fs::remove_dir_all(&lone).unwrap();
}

#[test]
fn vocabulary_prompt_fits_whisper_budget() {
    let Some(dir) = models_dir() else { return };
    voice::silence_native_logs();
    // Takes the native-setup lock, so it cannot overlap the other tests' model loads.
    let tokens =
        voice::prompt_token_count(&ModelFile::for_model(WhisperModel::BaseEn).path(&dir)).unwrap();
    println!(
        "vocabulary prompt: {} names, {tokens} of {} tokens",
        voice::vocabulary::names().len(),
        voice::vocabulary::MAX_PROMPT_TOKENS
    );
    assert!(
        tokens <= voice::vocabulary::MAX_PROMPT_TOKENS,
        "vocabulary.txt is {tokens} tokens; whisper.cpp keeps only {}",
        voice::vocabulary::MAX_PROMPT_TOKENS
    );
    // The transcriber uses all of it.
    let t = transcriber(false).unwrap();
    assert_eq!(t.prompt_tokens(), tokens);
    assert!(voice::prompt_token_count(Path::new("no/such/model.bin")).is_err());
}
