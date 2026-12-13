//! Live microphone check (PLAN step 12 hands-on). Opens the real microphone, so run it yourself:
//!
//! cargo run --release -p voice --example mic -- [--mic "device name"] [--cpu] [--save]
//!
//! Commands (type, then Enter):
//!   Enter  start recording / stop and transcribe
//!   t      a "tap": start, then cancel after 150 ms (audio discarded, mic closed)
//!   q      quit
//!
//! `--save` writes the last recording to data/mic-last.wav (gitignored) for listening.

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use voice::{MicRecorder, WhisperTranscriber};
use wikihelp_core::paths::{DEV_DATA_DIR, MODELS_DIR};
use wikihelp_core::{AudioClip, Recorder, Transcriber, WhisperModel};

fn main() {
    let mut mic = None;
    let mut force_cpu = false;
    let mut save = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--mic" => mic = args.next(),
            "--cpu" => force_cpu = true,
            "--save" => save = true,
            other => eprintln!("ignoring {other}"),
        }
    }
    voice::silence_native_logs();
    let data = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(DEV_DATA_DIR);

    let started = Instant::now();
    let rec = MicRecorder::new(mic.as_deref()).expect("open microphone device");
    let (rate, channels, format) = rec.device_format();
    println!(
        "Microphone: {} ({rate} Hz, {channels} ch, {format}); found in {} ms. The mic is NOT open yet.",
        rec.device_name(),
        started.elapsed().as_millis()
    );

    let models = data.join(MODELS_DIR);
    let transcriber = if voice::is_downloaded(&models, WhisperModel::BaseEn) {
        let started = Instant::now();
        let t = WhisperTranscriber::open(&models, WhisperModel::BaseEn, force_cpu)
            .expect("load Whisper");
        println!(
            "Whisper base.en on {} ready in {} ms",
            t.backend(),
            started.elapsed().as_millis()
        );
        Some(t)
    } else {
        println!("No model in {}; recording only.", models.display());
        None
    };

    println!("\nEnter = start/stop, t = tap test, q = quit");
    let stdin = std::io::stdin();
    let mut lines = stdin.lock().lines();
    while let Some(Ok(line)) = lines.next() {
        match line.trim() {
            "q" => break,
            "t" => {
                let started = Instant::now();
                rec.start().expect("start");
                let start_ms = started.elapsed().as_secs_f32() * 1000.0;
                std::thread::sleep(Duration::from_millis(150));
                rec.cancel();
                println!(
                    "tap: start() {start_ms:.1} ms, cancelled after 150 ms; recording={} (mic indicator should be gone)",
                    rec.is_recording()
                );
            }
            _ if !rec.is_recording() => {
                let started = Instant::now();
                rec.start().expect("start");
                let start_ms = started.elapsed().as_secs_f32() * 1000.0;
                let first_audio = wait_for_audio(&rec, started);
                match first_audio {
                    Some(ms) => println!(
                        "RECORDING. start() took {start_ms:.1} ms; first audio after {ms:.1} ms. Speak, then Enter."
                    ),
                    None => println!(
                        "RECORDING. start() took {start_ms:.1} ms; NO audio within 2 s. Enter to stop."
                    ),
                }
            }
            _ => {
                let started = Instant::now();
                let clip = rec.stop().expect("stop");
                let stop_ms = started.elapsed().as_secs_f32() * 1000.0;
                report(&clip, stop_ms, transcriber.as_ref());
                if save {
                    let path = data.join("mic-last.wav");
                    write_wav(&path, &clip);
                    println!("saved {}", path.display());
                }
            }
        }
    }
    rec.cancel();
}

/// Polls until the first samples arrive; returns the time since `started` in ms.
fn wait_for_audio(rec: &MicRecorder, started: Instant) -> Option<f32> {
    while started.elapsed() < Duration::from_secs(2) {
        if rec.recorded_ms() > 0 {
            return Some(started.elapsed().as_secs_f32() * 1000.0);
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    None
}

fn report(clip: &AudioClip, stop_ms: f32, transcriber: Option<&WhisperTranscriber>) {
    let peak = clip.samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    let loudest = voice::audio::peak_window_rms(&clip.samples);
    let gate = transcriber.map_or(voice::audio::SILENCE_RMS, WhisperTranscriber::silence_gate);
    println!(
        "stopped: stop() {stop_ms:.1} ms (incl. resampling) | {} ms at {} Hz | peak {:.1} dBFS | loudest 20 ms {:.1} dBFS (silence gate {:.1})",
        clip.duration_ms(),
        clip.sample_rate,
        db(peak),
        db(loudest),
        db(gate)
    );
    if let Some(t) = transcriber {
        let started = Instant::now();
        let speech = t.speech_detected(&clip.samples).unwrap_or(true);
        let text = t.transcribe(clip).expect("transcribe");
        println!(
            "speech detected: {speech} | transcript in {} ms: {text:?}",
            started.elapsed().as_millis()
        );
    }
    println!("Enter = start/stop, t = tap test, q = quit");
}

fn db(x: f32) -> f32 {
    20.0 * x.max(1e-9).log10()
}

fn write_wav(path: &PathBuf, clip: &AudioClip) {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: clip.sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(path, spec).expect("create wav");
    for &s in &clip.samples {
        w.write_sample((s.clamp(-1.0, 1.0) * 32767.0) as i16)
            .expect("write");
    }
    w.finalize().expect("finish wav");
}
