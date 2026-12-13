//! Helpers shared by the integration tests.

#![allow(dead_code)] // each test binary uses a different subset

use std::path::{Path, PathBuf};

use wikihelp_core::paths::{DEV_DATA_DIR, MODELS_DIR};
use wikihelp_core::{AudioClip, WHISPER_SAMPLE_RATE, WhisperModel};

/// The models folder (`WIKIHELP_MODELS`, else the workspace `data/models`) if base.en and the
/// VAD model are in it; otherwise prints why the test is skipped.
pub fn models_dir() -> Option<PathBuf> {
    let dir = std::env::var_os("WIKIHELP_MODELS").map_or_else(
        || {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../..")
                .join(DEV_DATA_DIR)
                .join(MODELS_DIR)
        },
        PathBuf::from,
    );
    if voice::is_downloaded(&dir, WhisperModel::BaseEn) {
        Some(dir)
    } else {
        eprintln!(
            "skipping: base.en or the VAD model is missing from {}; run `cargo run -p voice --example fetch_model`",
            dir.display()
        );
        None
    }
}

pub fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// Reads a 16 kHz mono 16-bit fixture.
pub fn read_wav(path: &Path) -> AudioClip {
    let mut reader = hound::WavReader::open(path).unwrap();
    let spec = reader.spec();
    assert_eq!(
        (spec.channels, spec.sample_rate, spec.bits_per_sample),
        (1, WHISPER_SAMPLE_RATE, 16),
        "{}",
        path.display()
    );
    AudioClip {
        samples: reader
            .samples::<i16>()
            .map(|s| f32::from(s.unwrap()) / 32768.0)
            .collect(),
        sample_rate: spec.sample_rate,
    }
}

/// Spacing and case don't matter ("Pwn hammer" is the Pwnhammer): answering normalizes them.
pub fn contains_name(transcript: &str, name: &str) -> bool {
    let squash = |s: &str| wikihelp_core::normalize_name(s).replace(' ', "");
    squash(transcript).contains(&squash(name))
}
