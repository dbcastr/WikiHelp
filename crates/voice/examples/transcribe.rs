//! Transcribes WAV files with and without the vocabulary prompt and prints timings.
//!
//! cargo run --release -p voice --example transcribe -- [--model base.en|small.en] [--cpu]
//!     [--threads N] [--verbose] [file.wav ...]
//!
//! Without files it runs every fixture in crates/voice/tests/fixtures. Models come from the
//! workspace data/models/ (`cargo run -p voice --example fetch_model`).

use std::path::{Path, PathBuf};
use std::time::Instant;

use voice::{ModelFile, WhisperTranscriber};
use wikihelp_core::paths::{DEV_DATA_DIR, MODELS_DIR};
use wikihelp_core::{AudioClip, Transcriber, WhisperModel};

fn main() {
    let mut model = WhisperModel::BaseEn;
    let mut force_cpu = false;
    let mut threads = None;
    let mut verbose = false;
    let mut files = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--model" => {
                model = match args.next().as_deref() {
                    Some("small.en") => WhisperModel::SmallEn,
                    _ => WhisperModel::BaseEn,
                }
            }
            "--cpu" => force_cpu = true,
            "--threads" => threads = args.next().and_then(|n| n.parse().ok()),
            "--verbose" => verbose = true,
            _ => files.push(PathBuf::from(arg)),
        }
    }
    if !verbose {
        voice::silence_native_logs();
    }
    if files.is_empty() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let mut wavs: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "wav"))
            .collect();
        wavs.sort();
        files = wavs;
    }

    let models_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(DEV_DATA_DIR)
        .join(MODELS_DIR);
    let path = ModelFile::for_model(model).path(&models_dir);
    let started = Instant::now();
    let mut t = WhisperTranscriber::load(&path, force_cpu).expect("load model");
    let load_ms = started.elapsed().as_millis();
    if let Some(n) = threads {
        t = t.with_threads(n);
    }
    let started = Instant::now();
    t = t
        .with_vad(&ModelFile::VAD.path(&models_dir))
        .expect("load VAD model");
    let vad_ms = started.elapsed().as_millis();
    println!(
        "model {} on {} | load (+ warm-up on a GPU) {load_ms} ms, VAD {vad_ms} ms | prompt {} tokens",
        model.name(),
        t.backend(),
        t.prompt_tokens()
    );

    let (mut total_plain, mut total_vocab) = (0u128, 0u128);
    for file in &files {
        let clip = read_wav(file);
        let name = file.file_stem().unwrap().to_string_lossy();
        let started = Instant::now();
        let plain = t.transcribe_samples(&clip.samples, false).unwrap();
        let plain_ms = started.elapsed().as_millis();
        let started = Instant::now();
        let vocab = t.transcribe(&clip).unwrap();
        let vocab_ms = started.elapsed().as_millis();
        total_plain += plain_ms;
        total_vocab += vocab_ms;
        println!(
            "{name:16} {:4} ms audio | plain {plain_ms:4} ms: {plain}\n{:16} {:>12} | vocab {vocab_ms:4} ms: {vocab}",
            clip.duration_ms(),
            "",
            ""
        );
    }
    let n = files.len().max(1) as u128;
    println!(
        "mean per clip: plain {} ms, vocab {} ms",
        total_plain / n,
        total_vocab / n
    );
}

fn read_wav(path: &Path) -> AudioClip {
    let mut reader = hound::WavReader::open(path).expect("open wav");
    let spec = reader.spec();
    assert_eq!(spec.channels, 1, "{}: mono expected", path.display());
    let samples = match spec.sample_format {
        hound::SampleFormat::Int => {
            let scale = 1.0 / (1u32 << (spec.bits_per_sample - 1)) as f32;
            reader
                .samples::<i32>()
                .map(|s| s.unwrap() as f32 * scale)
                .collect()
        }
        hound::SampleFormat::Float => reader.samples::<f32>().map(|s| s.unwrap()).collect(),
    };
    AudioClip {
        samples,
        sample_rate: spec.sample_rate,
    }
}
