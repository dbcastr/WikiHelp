//! Downloads a Whisper model and the voice-activity model into the workspace `data/models/`
//! (gitignored) or `--dir`, verifying their SHA-256. The app does the same into its data
//! folder on first run. With `--piper`, downloads the Piper engine and a Piper voice instead
//! (default voice if none is named; about 85 MB).
//!
//! cargo run -p voice --example fetch_model -- [base.en|small.en] [--dir FOLDER]
//! cargo run -p voice --example fetch_model -- --piper [VOICE] [--dir FOLDER]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use wikihelp_core::WhisperModel;
use wikihelp_core::paths::{DEV_DATA_DIR, MODELS_DIR};

#[tokio::main]
async fn main() {
    let mut model = WhisperModel::BaseEn;
    let mut dir = workspace_root().join(DEV_DATA_DIR).join(MODELS_DIR);
    let mut piper: Option<Option<String>> = None;
    let mut args = std::env::args().skip(1).peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "base.en" => model = WhisperModel::BaseEn,
            "small.en" => model = WhisperModel::SmallEn,
            "--piper" => piper = Some(args.next_if(|a| !a.starts_with("--"))),
            "--dir" => {
                dir = args
                    .next()
                    .map(PathBuf::from)
                    .expect("--dir needs a folder")
            }
            other => {
                eprintln!(
                    "unknown argument {other}; use base.en, small.en, --piper [VOICE] or --dir FOLDER"
                );
                std::process::exit(2);
            }
        }
    }
    if let Some(voice) = piper {
        fetch_piper(&dir, voice.as_deref()).await;
        return;
    }
    let file = voice::ModelFile::for_model(model);
    println!(
        "{} and {} -> {}",
        file.url(),
        voice::ModelFile::VAD.url(),
        dir.display()
    );
    let started = Instant::now();
    let mut last_pct = u64::MAX;
    let result = voice::download_model(&dir, model, |done, total| {
        let pct = done * 100 / total.max(1);
        if pct != last_pct {
            last_pct = pct;
            print!("\r{pct:3}% ({} / {} MB)", done >> 20, total >> 20);
            let _ = std::io::stdout().flush();
        }
    })
    .await;
    println!();
    match result {
        Ok(path) => println!(
            "ok: {} in {:.1} s (size and SHA-256 verified)",
            path.display(),
            started.elapsed().as_secs_f32()
        ),
        Err(e) => {
            eprintln!("failed: {e}");
            std::process::exit(1);
        }
    }
}

async fn fetch_piper(dir: &Path, voice: Option<&str>) {
    let name = voice.unwrap_or(voice::DEFAULT_PIPER_VOICE);
    println!("Piper engine and voice {name} -> {}", dir.display());
    let started = Instant::now();
    let mut last_pct = u64::MAX;
    let result = voice::download_piper(dir, voice, |done, total| {
        let pct = done * 100 / total.max(1);
        if pct != last_pct {
            last_pct = pct;
            print!("\r{pct:3}% ({} / {} MB)", done >> 20, total >> 20);
            let _ = std::io::stdout().flush();
        }
    })
    .await;
    println!();
    match result {
        Ok(()) => println!(
            "ok: Piper with {name} in {:.1} s (sizes and SHA-256 verified)",
            started.elapsed().as_secs_f32()
        ),
        Err(e) => {
            eprintln!("failed: {e}");
            std::process::exit(1);
        }
    }
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}
