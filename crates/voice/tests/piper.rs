//! Real Piper synthesis (PLAN "Speech engine"): local, offline and free once the engine and a
//! voice are downloaded (`cargo run -p voice --example fetch_model -- --piper`); skips with a
//! message otherwise. Override the folder with `WIKIHELP_MODELS`. Nothing is played: the audio
//! is only measured.
//!
//! Ignored: it runs the downloaded `piper.exe`, which only the user does (agents never pass
//! `--ignored`):
//!
//! ```text
//! cargo test -p voice --test piper -- --ignored --nocapture
//! ```

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use voice::{PiperSpeech, SpeechClient};
use wikihelp_core::paths::{DEV_DATA_DIR, MODELS_DIR};

fn models_dir() -> PathBuf {
    std::env::var_os("WIKIHELP_MODELS").map_or_else(
        || {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../..")
                .join(DEV_DATA_DIR)
                .join(MODELS_DIR)
        },
        PathBuf::from,
    )
}

/// An installed voice, the default one if it is there.
fn installed_voice(dir: &Path) -> Option<&'static str> {
    let installed = voice::installed_piper_voices(dir);
    let names: Vec<&str> = installed.iter().map(|v| v.name).collect();
    names
        .iter()
        .find(|n| **n == voice::DEFAULT_PIPER_VOICE)
        .or(names.first())
        .copied()
}

#[tokio::test]
#[ignore = "runs the downloaded piper.exe; user runs it"]
async fn piper_speaks_a_question_offline() {
    let dir = models_dir();
    let Some(name) = installed_voice(&dir) else {
        eprintln!(
            "skipping: no Piper engine and voice in {}; run `cargo run -p voice --example fetch_model -- --piper`",
            dir.display()
        );
        return;
    };
    let piper = PiperSpeech::new(&dir, Some(name));
    assert!(piper.is_available());
    let text = "How do I craft the Zenith? You need a Terra Blade, a Meowmere and a Star Wrath.";
    // The first run includes reading the voice from a cold disk; the second shows the usual.
    for run in 1..=2 {
        let started = Instant::now();
        let mut stream = piper.synthesize(text, "alloy").await.unwrap();
        let mut first = None;
        let mut samples = 0usize;
        let mut peak = 0i32;
        while let Some(chunk) = stream.next_chunk().await.unwrap() {
            first.get_or_insert(started.elapsed());
            samples += chunk.len();
            peak = chunk.iter().fold(peak, |m, &s| m.max(i32::from(s).abs()));
        }
        let total = started.elapsed();
        let seconds = samples as f64 / f64::from(piper.sample_rate());
        println!(
            "{name} run {run}: first audio after {} ms, all after {} ms, {seconds:.2} s of audio (real-time factor {:.2}), peak {peak}",
            first.unwrap().as_millis(),
            total.as_millis(),
            total.as_secs_f64() / seconds
        );
        assert!((2.0..15.0).contains(&seconds), "{seconds} s of audio");
        assert!(peak > 1_000, "audio is silent");
    }

    // Dropping the stream mid-reply ends it at once (the process is killed).
    let mut stream = piper.synthesize(&text.repeat(20), "alloy").await.unwrap();
    stream.next_chunk().await.unwrap().expect("audio");
    let dropped = Instant::now();
    drop(stream);
    assert!(dropped.elapsed() < Duration::from_millis(100));
}
