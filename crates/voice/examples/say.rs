//! Speaks a sentence on the default output device with OpenAI or Piper (PLAN step 15 and
//! "Speech engine"), and prints how long each stage took. The speaker is built from voice
//! settings as the app builds it, so with the OpenAI engine Piper takes over when OpenAI can't
//! be used (no key, offline, API error), if Piper is installed.
//!
//! ```text
//! cargo run -p voice --example say                          # OpenAI, alloy, the test sentence
//! cargo run -p voice --example say -- --voice marin         # another OpenAI voice
//! cargo run -p voice --example say -- --engine piper        # Piper, the default Piper voice
//! cargo run -p voice --example say -- --engine piper --piper-voice en_US-bryce-medium
//! cargo run -p voice --example say -- "Any text you like."
//! cargo run -p voice --example say -- --stop-after 3        # stop() during the counting
//! cargo run -p voice --example say -- --interrupt-after 3   # a new reply cuts the first one
//! cargo run -p voice --example say -- --no-fallback         # OpenAI only, errors shown
//! cargo run -p voice --example say -- --model tts-1         # compare OpenAI latency
//! cargo run -p voice --example say -- --list                # voices, no request
//! ```
//!
//! OpenAI needs `OPENAI_API_KEY`; each run sends one request (two with `--interrupt-after`) for
//! a few seconds of speech: well under a cent. Piper is free and offline once downloaded:
//! `cargo run -p voice --example fetch_model -- --piper [VOICE]`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use voice::tts::{self, DEFAULT_VOICE};
use voice::{DefaultOutput, OpenAiTts, PiperSpeech, SpeechTimings, TtsConfig, TtsSpeaker};
use wikihelp_core::paths::{DEV_DATA_DIR, MODELS_DIR};
use wikihelp_core::{Speaker, SpeechEngine, VoiceSettings};

struct Args {
    settings: VoiceSettings,
    model: String,
    text: Option<String>,
    stop_after: Option<f32>,
    interrupt_after: Option<f32>,
    list: bool,
}

fn parse_args() -> Args {
    let mut args = Args {
        settings: VoiceSettings::default(),
        model: tts::DEFAULT_MODEL.into(),
        text: None,
        stop_after: None,
        interrupt_after: None,
        list: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().unwrap_or_else(|| panic!("{name} needs a value"));
        match arg.as_str() {
            "--voice" => args.settings.voice = value("--voice"),
            "--engine" => {
                args.settings.engine = match value("--engine").as_str() {
                    "openai" | "open_ai" => SpeechEngine::OpenAi,
                    "piper" => SpeechEngine::Piper,
                    other => panic!("unknown engine {other}; use openai or piper"),
                }
            }
            "--piper-voice" => args.settings.piper_voice = Some(value("--piper-voice")),
            "--no-fallback" => args.settings.fallback_to_piper = false,
            "--model" => args.model = value("--model"),
            "--stop-after" => {
                args.stop_after = Some(value("--stop-after").parse().expect("seconds"))
            }
            "--interrupt-after" => {
                args.interrupt_after = Some(value("--interrupt-after").parse().expect("seconds"));
            }
            "--list" => args.list = true,
            _ if arg.starts_with("--") => panic!("unknown option {arg}"),
            _ => args.text = Some(arg),
        }
    }
    args
}

fn models_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(DEV_DATA_DIR)
        .join(MODELS_DIR)
}

fn engine_name(engine: SpeechEngine) -> &'static str {
    match engine {
        SpeechEngine::OpenAi => "OpenAI",
        SpeechEngine::Piper => "Piper",
    }
}

#[tokio::main]
async fn main() {
    let args = parse_args();
    let models = models_dir();
    if args.list {
        println!(
            "OpenAI voices of {}: {}",
            args.model,
            tts::voices_for(&args.model).join(", ")
        );
        println!("Piper voices (default {}):", voice::DEFAULT_PIPER_VOICE);
        let installed = voice::installed_piper_voices(&models);
        for v in voice::piper_voices() {
            let mark = if installed.contains(&v) {
                "installed"
            } else {
                "not downloaded"
            };
            println!(
                "  {} - {}, recordings {} ({mark})",
                v.name, v.description, v.data_license
            );
        }
        return;
    }
    let s = &args.settings;
    let speaking = match s.engine {
        SpeechEngine::OpenAi => format!("the {} voice", s.voice),
        SpeechEngine::Piper => "Piper".to_owned(),
    };
    let text = args.text.clone().unwrap_or_else(|| {
        format!(
            "Hi, this is WikiHelp, speaking with {speaking}. One, two, three, four, five, six, seven, eight, nine, ten."
        )
    });

    let config = TtsConfig {
        model: args.model.clone(),
        ..TtsConfig::default()
    };
    let openai = Arc::new(OpenAiTts::from_env(config).expect("HTTP client"));
    let piper = Arc::new(PiperSpeech::new(&models, s.piper_voice.as_deref()));
    let piper_ready = piper.is_installed();
    let can_fall_back = s.engine == SpeechEngine::OpenAi && s.fallback_to_piper && piper_ready;
    if s.engine == SpeechEngine::Piper && !piper_ready {
        eprintln!(
            "Piper voice {} is not downloaded to {}; run: cargo run -p voice --example fetch_model -- --piper {}",
            piper.voice_name(),
            models.display(),
            piper.voice_name()
        );
        std::process::exit(1);
    }
    if s.engine == SpeechEngine::OpenAi && !openai.has_key() {
        if can_fall_back {
            println!("OPENAI_API_KEY is not set: Piper should take over (fallback)");
        } else {
            eprintln!(
                "OPENAI_API_KEY is not set, and Piper is not installed or --no-fallback is on"
            );
            std::process::exit(1);
        }
    }
    let speaker = Arc::new(TtsSpeaker::from_settings(
        s,
        openai,
        piper.clone(),
        Arc::new(DefaultOutput),
    ));

    match (
        voice::default_speaker(),
        voice::playback::default_speaker_format(),
    ) {
        (Some(name), Some((rate, channels, format))) => {
            println!("output: {name} ({rate} Hz, {channels} ch, {format})");
        }
        _ => println!("output: no default output device found"),
    }
    match s.engine {
        SpeechEngine::OpenAi => println!(
            "engine OpenAI ({}, voice {}), fallback: {}",
            args.model,
            s.voice,
            if can_fall_back {
                format!("Piper {}", piper.voice_name())
            } else {
                "none".to_owned()
            }
        ),
        SpeechEngine::Piper => println!("engine Piper (voice {})", piper.voice_name()),
    }
    println!("saying: {text}");

    let voice_name = if s.voice.is_empty() {
        DEFAULT_VOICE.to_owned()
    } else {
        s.voice.clone()
    };
    let started = Instant::now();
    let task = tokio::spawn({
        let speaker = Arc::clone(&speaker);
        let voice_name = voice_name.clone();
        async move { speaker.speak(&text, &voice_name).await }
    });

    if let Some(secs) = args.stop_after {
        tokio::time::sleep(Duration::from_secs_f32(secs)).await;
        let stopped = Instant::now();
        speaker.stop();
        let result = task.await.unwrap();
        println!(
            "stop() after {secs} s: speak returned {result:?} {:.1} ms later",
            ms(stopped.elapsed())
        );
        report(&speaker, speaker.last_timings(), started);
        return;
    }

    if let Some(secs) = args.interrupt_after {
        tokio::time::sleep(Duration::from_secs_f32(secs)).await;
        let first_timings = speaker.last_timings();
        let second = "Second answer. The first one was cut off.";
        println!("new reply after {secs} s: {second}");
        let second_started = Instant::now();
        let result = speaker.speak(second, &voice_name).await;
        println!("first reply: {:?}", task.await.unwrap());
        report(&speaker, first_timings, started);
        println!("second reply: {result:?}");
        report(&speaker, speaker.last_timings(), second_started);
        return;
    }

    let result = task.await.unwrap();
    println!("result: {result:?}");
    report(&speaker, speaker.last_timings(), started);
}

fn report(speaker: &TtsSpeaker, timings: Option<SpeechTimings>, started: Instant) {
    let Some(t) = timings else { return };
    let show = |d: Option<Duration>| d.map_or("-".to_owned(), |d| format!("{:.0} ms", ms(d)));
    println!(
        "  spoken by {} | first audio from the engine {} | first sound to the device {} | device buffer {} | stop to silence {} | total {:.0} ms",
        speaker.last_engine().map_or("-", engine_name),
        show(t.first_audio),
        show(t.first_output),
        show(t.device_latency),
        show(t.stop_to_silence),
        ms(started.elapsed())
    );
    for w in speaker.warnings() {
        println!("  warning: {w}");
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}
