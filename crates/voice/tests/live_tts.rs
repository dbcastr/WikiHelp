//! OpenAI text to speech against the real API (PLAN step 15). Paid: every test here is
//! ignored and is run only by the user, with `OPENAI_API_KEY` set:
//!
//! ```text
//! cargo test -p voice --test live_tts -- --ignored --nocapture
//! ```
//!
//! Nothing is played: the audio is only measured.

use std::time::Instant;

use voice::{OpenAiTts, SpeechClient, TtsConfig};
use wikihelp_core::Error;

fn client() -> OpenAiTts {
    let tts = OpenAiTts::from_env(TtsConfig::default()).unwrap();
    assert!(tts.has_key(), "set OPENAI_API_KEY");
    tts
}

#[tokio::test]
#[ignore = "live API"]
async fn speaks_a_short_sentence() {
    let tts = client();
    let started = Instant::now();
    let mut stream = tts
        .synthesize("How do I craft the Zenith?", "alloy")
        .await
        .unwrap();
    let headers = started.elapsed();
    let mut first = None;
    let mut samples = 0;
    let mut peak = 0i32;
    while let Some(chunk) = stream.next_chunk().await.unwrap() {
        first.get_or_insert(started.elapsed());
        samples += chunk.len();
        peak = chunk.iter().fold(peak, |m, &s| m.max(i32::from(s).abs()));
    }
    let seconds = samples as f32 / tts.sample_rate() as f32;
    println!(
        "{}: response after {} ms, first audio after {} ms, all after {} ms; {seconds:.2} s of audio, peak {peak}",
        tts.config().model,
        headers.as_millis(),
        first.unwrap().as_millis(),
        started.elapsed().as_millis()
    );
    assert!((0.8..6.0).contains(&seconds), "{seconds} s of audio");
    assert!(peak > 1_000, "audio is silent");
}

#[tokio::test]
#[ignore = "live API"]
async fn unknown_voice_is_an_api_error() {
    let err = client()
        .synthesize("Hello.", "no-such-voice")
        .await
        .err()
        .unwrap();
    println!("{err}");
    assert!(
        matches!(
            err,
            Error::Api {
                service: "OpenAI",
                status: 400,
                ..
            }
        ),
        "{err:?}"
    );
}

/// The settings screen's key check (`GET /v1/models`, free): the real key works, a wrong one
/// is rejected with 401.
#[tokio::test]
#[ignore = "live API"]
async fn check_key_accepts_the_real_key_and_rejects_a_wrong_one() {
    let key = std::env::var("OPENAI_API_KEY").expect("set OPENAI_API_KEY");
    let tts = OpenAiTts::new(TtsConfig::default(), None).unwrap();
    tts.check_key(&key).await.unwrap();
    let err = tts.check_key("sk-wrong").await.unwrap_err();
    println!("{err}");
    assert!(
        matches!(
            err,
            Error::Api {
                service: "OpenAI",
                status: 401,
                ..
            }
        ),
        "{err:?}"
    );
    assert!(!tts.has_key());
}

#[tokio::test]
#[ignore = "live API"]
async fn wrong_key_is_an_api_error() {
    let tts = OpenAiTts::new(TtsConfig::default(), Some("sk-wrong".into())).unwrap();
    let err = tts.synthesize("Hello.", "alloy").await.err().unwrap();
    println!("{err}");
    assert!(
        matches!(
            err,
            Error::Api {
                service: "OpenAI",
                status: 401,
                ..
            }
        ),
        "{err:?}"
    );
}
