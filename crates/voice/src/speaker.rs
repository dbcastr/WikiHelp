//! Spoken replies (PLAN step 15 and "Speech engine"): [`TtsSpeaker`] implements
//! `wikihelp_core::Speaker` on a [`SpeechClient`] (OpenAI or Piper) and an [`AudioOutput`]
//! (the default output device).
//!
//! `speak` opens the output device while the request is in flight and starts playing with the
//! first chunk of audio, resampled to the device's rate as it streams in. Long answers are read
//! in full (OpenAI: in requests of about a minute of speech, the next one sent while the last
//! still plays). `stop` silences the device at its next buffer and drops the request or kills
//! Piper; a new `speak` stops the one before it. Dropping a `speak` future also stops it. If the
//! engine fails once audio has arrived, what arrived still plays (a stop still cuts it) before
//! the error is returned; if the device stops taking audio for 2 s, `speak` fails.
//!
//! Engines ([`TtsSpeaker::from_settings`]): with `engine = piper`, Piper always speaks. With
//! `engine = open_ai`, OpenAI speaks; when it can't start a reply (no key, offline, an API
//! error) and `fallback_to_piper` is on and a Piper voice is installed, Piper speaks that same
//! reply, with one console warning per session. After an error saying the model is gone
//! (OpenAI retires its Speech API models on 2027-01-06), OpenAI is skipped for the rest of the
//! session. A reply never moves to Piper after a stop, or once OpenAI audio has started.
//!
//! `speak` needs a Tokio runtime (Tauri's async runtime is one).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::sync::watch;
use wikihelp_core::{Error, Result, Speaker, SpeechEngine, VoiceSettings};

use crate::audio::StreamResampler;
use crate::playback::{AudioOutput, DefaultOutput, PlaybackQueue, SpeechTimings};
use crate::tts::{DEFAULT_VOICE, OpenAiTts, PcmStream, SpeechClient, TtsConfig, split_text};

/// Audio decoded ahead of playback before reading from the network pauses (bounds memory for
/// a long answer: 20 s at 48 kHz is 3.8 MB).
const MAX_BUFFERED_SECS: usize = 20;

/// Silence played after the speech before `speak` resolves, so the end has left the device.
const TAIL: Duration = Duration::from_millis(100);

/// [`Speaker`] that speaks with a [`SpeechClient`] through an [`AudioOutput`], with an
/// optional fallback engine.
pub struct TtsSpeaker {
    primary: Arc<dyn SpeechClient>,
    fallback: Option<Arc<dyn SpeechClient>>,
    output: Arc<dyn AudioOutput>,
    current: Mutex<Option<Playing>>,
    /// The latest reply's queue, for [`Self::last_timings`].
    last: Mutex<Option<Arc<PlaybackQueue>>>,
    last_engine: Mutex<Option<SpeechEngine>>,
    next_id: AtomicU64,
    /// The primary engine's model is gone: replies go straight to the fallback.
    primary_retired: AtomicBool,
    warned_fallback: AtomicBool,
    /// Console warnings printed so far.
    warnings: Mutex<Vec<String>>,
}

/// The reply being spoken.
struct Playing {
    id: u64,
    cancel: watch::Sender<bool>,
    queue: Arc<PlaybackQueue>,
}

impl Playing {
    /// Silences it now and makes its `speak` return `Error::Cancelled`.
    fn stop(self) {
        self.queue.stop();
        let _ = self.cancel.send(true);
    }
}

/// A reply that has started: the engine speaking it, the text in request-sized parts, and the
/// first part's audio.
type Started = (Arc<dyn SpeechClient>, Vec<String>, Box<dyn PcmStream>);

impl TtsSpeaker {
    /// One engine, no fallback.
    pub fn new(client: Arc<dyn SpeechClient>, output: Arc<dyn AudioOutput>) -> Self {
        Self::with_fallback(client, None, output)
    }

    /// `primary`, and `fallback` when the primary can't start a reply (see the module docs).
    pub fn with_fallback(
        primary: Arc<dyn SpeechClient>,
        fallback: Option<Arc<dyn SpeechClient>>,
        output: Arc<dyn AudioOutput>,
    ) -> Self {
        Self {
            primary,
            fallback,
            output,
            current: Mutex::new(None),
            last: Mutex::new(None),
            last_engine: Mutex::new(None),
            next_id: AtomicU64::new(0),
            primary_retired: AtomicBool::new(false),
            warned_fallback: AtomicBool::new(false),
            warnings: Mutex::new(Vec::new()),
        }
    }

    /// The speaker the voice settings ask for: Piper alone for `engine = piper`; OpenAI, with
    /// Piper as the fallback if `fallback_to_piper`, for `engine = open_ai`.
    ///
    /// In the app: `openai` is an `Arc<OpenAiTts>` (keep a clone for `set_api_key`), `piper`
    /// is `Arc::new(PiperSpeech::new(models_dir, settings.piper_voice.as_deref()))`, `output`
    /// is `Arc::new(DefaultOutput)`. Rebuild the speaker when the voice settings change.
    pub fn from_settings(
        settings: &VoiceSettings,
        openai: Arc<dyn SpeechClient>,
        piper: Arc<dyn SpeechClient>,
        output: Arc<dyn AudioOutput>,
    ) -> Self {
        match settings.engine {
            SpeechEngine::Piper => Self::new(piper, output),
            SpeechEngine::OpenAi => {
                Self::with_fallback(openai, settings.fallback_to_piper.then_some(piper), output)
            }
        }
    }

    /// OpenAI voices on the default output device, without a fallback. To change the key later
    /// (settings screen), build the [`OpenAiTts`] yourself, keep an `Arc` to it for
    /// [`OpenAiTts::set_api_key`], and use [`Self::new`] or [`Self::from_settings`].
    pub fn openai(config: TtsConfig, api_key: Option<String>) -> Result<Self> {
        Ok(Self::new(
            Arc::new(OpenAiTts::new(config, api_key)?),
            Arc::new(DefaultOutput),
        ))
    }

    /// The engine tried first.
    pub fn engine(&self) -> SpeechEngine {
        self.primary.engine()
    }

    /// `true` from the start of `speak` until it resolves or `stop` is called.
    pub fn is_speaking(&self) -> bool {
        lock(&self.current).is_some()
    }

    /// Timings of the latest reply (so far, if it is still playing).
    pub fn last_timings(&self) -> Option<SpeechTimings> {
        lock(&self.last).as_ref().map(|q| q.timings())
    }

    /// The engine that spoke (or is speaking) the latest reply.
    pub fn last_engine(&self) -> Option<SpeechEngine> {
        *lock(&self.last_engine)
    }

    /// The console warnings printed so far (at most one per kind per session).
    pub fn warnings(&self) -> Vec<String> {
        lock(&self.warnings).clone()
    }

    fn warn(&self, message: String) {
        eprintln!("voice: {message}");
        lock(&self.warnings).push(message);
    }

    /// Starts a reply on the primary engine, or on the fallback when the primary can't be used.
    async fn start(&self, text: &str, voice: &str) -> Result<Started> {
        let fallback = self.fallback.as_ref().filter(|f| f.is_available());
        if let Some(fallback) = fallback
            && self.primary_retired.load(Ordering::Relaxed)
        {
            return start_on(fallback, text, voice).await;
        }
        match start_on(&self.primary, text, voice).await {
            Ok(started) => Ok(started),
            Err(error) => match fallback {
                Some(fallback) if can_fall_back(&error) => {
                    self.note_fallback(&error, fallback.engine());
                    start_on(fallback, text, voice).await
                }
                _ => Err(error),
            },
        }
    }

    /// Warns about a fallback: once per session, plus once when the primary's model is gone.
    fn note_fallback(&self, error: &Error, to: SpeechEngine) {
        let from = engine_name(self.primary.engine());
        let to = engine_name(to);
        if model_is_gone(error) {
            if !self.primary_retired.swap(true, Ordering::Relaxed) {
                self.warn(format!(
                    "{from} can't use its speech model ({error}): it was retired, or this key has no access to it; {to} speaks for the rest of the session"
                ));
            }
        } else if !self.warned_fallback.swap(true, Ordering::Relaxed) {
            self.warn(format!(
                "{from} speech failed ({error}); {to} speaks instead (later fallbacks are not reported)"
            ));
        }
    }

    /// Requests, streams and plays `text`; see the module docs.
    async fn play(&self, text: &str, voice: &str, queue: &Arc<PlaybackQueue>) -> Result<()> {
        if text.trim().is_empty() {
            return Ok(());
        }
        let voice = match voice.trim() {
            "" => DEFAULT_VOICE,
            v => v,
        };

        // Open the device while the request is in flight. If the request fails, the device is
        // closed when the open finishes (the handle is dropped with the task's output).
        let device = tokio::task::spawn_blocking({
            let output = Arc::clone(&self.output);
            let queue = Arc::clone(queue);
            move || output.open(queue)
        });
        let (client, parts, mut stream) = self.start(text, voice).await?;
        *lock(&self.last_engine) = Some(client.engine());
        let (_device, rate) = device
            .await
            .map_err(|e| Error::Audio(format!("opening the audio output: {e}")))??;

        let mut resampler = StreamResampler::new(client.sample_rate(), rate)?;
        let max_buffered = rate as usize * MAX_BUFFERED_SECS;
        // Room for the read-ahead and one more network chunk, so a push never reallocates
        // while the audio callback waits for the lock.
        queue.reserve(max_buffered + rate as usize);
        let mut out = Vec::new();
        // An engine error once the reply has started (a dropped connection, Piper failing):
        // what is already decoded still plays, then the error is returned.
        let mut failure = None;
        'parts: for (i, part) in parts.iter().enumerate() {
            if i > 0 {
                match client.synthesize(part, voice).await {
                    Ok(next) => stream = next,
                    Err(e) => {
                        failure = Some(e);
                        break;
                    }
                }
            }
            loop {
                let chunk = match stream.next_chunk().await {
                    Ok(Some(chunk)) => chunk,
                    Ok(None) => break,
                    Err(e) => {
                        failure = Some(e);
                        break 'parts;
                    }
                };
                queue.note_audio();
                let samples: Vec<f32> = chunk.iter().map(|&s| f32::from(s) / 32_768.0).collect();
                out.clear();
                resampler.push(&samples, &mut out)?;
                queue.push(&out);
                queue.check()?;
                wait_for_room(queue, max_buffered).await?;
            }
        }
        // Close the connection or end Piper now; only playback is left.
        drop(stream);
        out.clear();
        resampler.finish(&mut out)?;
        queue.push(&out);

        // Wait for the speech to play out (a stop still cuts it); give up if the device stops
        // asking for audio.
        let left = Duration::from_secs_f64(queue.buffered() as f64 / f64::from(rate.max(1)));
        queue.finish((f64::from(rate) * TAIL.as_secs_f64()) as usize);
        tokio::time::timeout(left + TAIL + STALL, queue.drained())
            .await
            .map_err(|_| stalled())??;
        failure.map_or(Ok(()), Err)
    }
}

/// How long the device may stop taking audio before `speak` gives up.
const STALL: Duration = Duration::from_secs(2);

fn stalled() -> Error {
    Error::Audio("audio output stopped playing".into())
}

/// Waits while more than `max` samples are queued (the read-ahead is full). Fails if the device
/// stops taking audio: the queue has not shrunk for [`STALL`].
async fn wait_for_room(queue: &PlaybackQueue, max: usize) -> Result<()> {
    let mut lowest = queue.buffered();
    let mut since = Instant::now();
    while queue.buffered() > max {
        tokio::time::sleep(Duration::from_millis(50)).await;
        queue.check()?;
        let now = queue.buffered();
        if now < lowest {
            lowest = now;
            since = Instant::now();
        } else if since.elapsed() >= STALL {
            return Err(stalled());
        }
    }
    Ok(())
}

/// Starts `text` on `client`: splits it for the engine and requests the first part.
async fn start_on(client: &Arc<dyn SpeechClient>, text: &str, voice: &str) -> Result<Started> {
    let parts = split_text(text, client.max_input_chars());
    let first = parts.first().ok_or(Error::Cancelled)?;
    let stream = client.synthesize(first, voice).await?;
    Ok((Arc::clone(client), parts, stream))
}

/// Errors after which the same reply may be spoken by the fallback: the engine could not be
/// used (no key, no connection, the service refused). Not a stop, not a sound-card failure.
fn can_fall_back(error: &Error) -> bool {
    matches!(
        error,
        Error::MissingKey(_) | Error::Offline(_) | Error::Api { .. }
    )
}

/// An API error saying the model can't be used any more: 404 or 410 (retired, or no access
/// with this key), or a 400 with the code `model_not_found` or saying the model is deprecated,
/// does not exist or was shut down.
fn model_is_gone(error: &Error) -> bool {
    match error {
        Error::Api {
            status: 404 | 410, ..
        } => true,
        Error::Api {
            status: 400,
            message,
            ..
        } => {
            let m = message.to_lowercase();
            m.contains("model_not_found")
                || (m.contains("model")
                    && ["deprecat", "does not exist", "shut down", "no longer"]
                        .iter()
                        .any(|w| m.contains(w)))
        }
        _ => false,
    }
}

fn engine_name(engine: SpeechEngine) -> &'static str {
    match engine {
        SpeechEngine::OpenAi => "OpenAI",
        SpeechEngine::Piper => "Piper",
    }
}

#[async_trait]
impl Speaker for TtsSpeaker {
    /// Speaks `text` (the OpenAI engine uses `voice`, empty meaning [`DEFAULT_VOICE`]; Piper
    /// uses its own voice). Resolves when playback ends, with `Error::Cancelled` after `stop`
    /// or a newer `speak`, or with the error that ended it: `MissingKey`, `Offline`, `Api`
    /// (when no fallback took over) or `Audio`. Empty text resolves at once, after stopping
    /// any earlier reply.
    async fn speak(&self, text: &str, voice: &str) -> Result<()> {
        let queue = Arc::new(PlaybackQueue::new());
        let (cancel, mut cancelled) = watch::channel(false);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut current = lock(&self.current);
            if let Some(old) = current.take() {
                old.stop();
            }
            *current = Some(Playing {
                id,
                cancel,
                queue: Arc::clone(&queue),
            });
        }
        *lock(&self.last) = Some(Arc::clone(&queue));
        // However this ends (done, failed, stopped, or the future dropped by the caller), it
        // ends silent and no longer current.
        let _finish = Finish {
            speaker: self,
            id,
            queue: &queue,
        };

        tokio::select! {
            biased;
            () = async {
                // Also ends if the sender is gone, which only happens after a stop.
                let _ = cancelled.wait_for(|stop| *stop).await;
            } => Err(Error::Cancelled),
            r = self.play(text, voice, &queue) => r,
        }
    }

    fn stop(&self) {
        let playing = lock(&self.current).take();
        if let Some(p) = playing {
            p.stop();
        }
    }
}

/// Clean-up at the end of one `speak`.
struct Finish<'a> {
    speaker: &'a TtsSpeaker,
    id: u64,
    queue: &'a PlaybackQueue,
}

impl Drop for Finish<'_> {
    fn drop(&mut self) {
        self.queue.halt();
        let mut current = lock(&self.speaker.current);
        if current.as_ref().is_some_and(|p| p.id == self.id) {
            *current = None;
        }
    }
}

/// Locks a mutex, ignoring poisoning: the guarded data stays valid even if a holder panicked.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    /// Counts live objects: +1 on creation, -1 on drop.
    struct Live(Arc<AtomicUsize>);
    impl Live {
        fn new(count: &Arc<AtomicUsize>) -> Self {
            count.fetch_add(1, Ordering::SeqCst);
            Self(Arc::clone(count))
        }
    }
    impl Drop for Live {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Speaks every request as a 440 Hz tone, `seconds` long, in 50 ms chunks, as fast as it
    /// is read (faster than the fake device plays it).
    struct FakeClient {
        engine: SpeechEngine,
        rate: u32,
        seconds: f32,
        available: bool,
        /// `synthesize` never returns (a request still in flight).
        hang: bool,
        /// `synthesize` fails with this.
        fail: Option<fn() -> Error>,
        /// The stream fails (connection reset) after this many seconds of audio.
        fail_after: Option<f32>,
        max_chars: usize,
        calls: Mutex<Vec<(String, String)>>,
        /// Requests not yet dropped.
        live: Arc<AtomicUsize>,
    }

    impl FakeClient {
        /// OpenAI-like: 24 kHz.
        fn new(seconds: f32) -> Self {
            Self {
                engine: SpeechEngine::OpenAi,
                rate: 24_000,
                seconds,
                available: true,
                hang: false,
                fail: None,
                fail_after: None,
                max_chars: 4096,
                calls: Mutex::new(Vec::new()),
                live: Arc::new(AtomicUsize::new(0)),
            }
        }

        /// Piper-like: 22.05 kHz, any length.
        fn piper(seconds: f32) -> Self {
            Self {
                engine: SpeechEngine::Piper,
                rate: 22_050,
                max_chars: usize::MAX,
                ..Self::new(seconds)
            }
        }

        fn failing(mut self, fail: fn() -> Error) -> Self {
            self.fail = Some(fail);
            self
        }

        fn texts(&self) -> Vec<String> {
            lock(&self.calls).iter().map(|c| c.0.clone()).collect()
        }
    }

    struct FakeStream {
        next: usize,
        total: usize,
        rate: u32,
        /// Fails after this many samples.
        fail_after: Option<usize>,
        _live: Live,
    }

    #[async_trait]
    impl PcmStream for FakeStream {
        async fn next_chunk(&mut self) -> Result<Option<Vec<i16>>> {
            if self.next >= self.total {
                return Ok(None);
            }
            if self.fail_after.is_some_and(|n| self.next >= n) {
                return Err(Error::Offline("connection reset".into()));
            }
            // Arrives "over the network": other tasks (a stop) get to run in between.
            tokio::task::yield_now().await;
            let end = (self.next + self.rate as usize / 20).min(self.total);
            let rate = self.rate as f32;
            let chunk = (self.next..end)
                .map(|i| (16_000.0 * (TAU * 440.0 * i as f32 / rate).sin()) as i16)
                .collect();
            self.next = end;
            Ok(Some(chunk))
        }
    }

    #[async_trait]
    impl SpeechClient for FakeClient {
        fn engine(&self) -> SpeechEngine {
            self.engine
        }
        fn is_available(&self) -> bool {
            self.available
        }
        fn sample_rate(&self) -> u32 {
            self.rate
        }
        fn max_input_chars(&self) -> usize {
            self.max_chars
        }
        async fn synthesize(&self, text: &str, voice: &str) -> Result<Box<dyn PcmStream>> {
            lock(&self.calls).push((text.to_owned(), voice.to_owned()));
            let live = Live::new(&self.live);
            if let Some(fail) = self.fail {
                return Err(fail());
            }
            if self.hang {
                std::future::pending::<()>().await;
            }
            Ok(Box::new(FakeStream {
                next: 0,
                total: (self.rate as f32 * self.seconds) as usize,
                rate: self.rate,
                fail_after: self.fail_after.map(|s| (self.rate as f32 * s) as usize),
                _live: live,
            }))
        }
    }

    /// A 48 kHz stereo "device" that plays 10 times faster than real time and records the left
    /// channel.
    struct FakeOutput {
        fail: bool,
        /// Opens, then never asks for audio (a device that silently stopped).
        stall: bool,
        played: Arc<Mutex<Vec<f32>>>,
        open: Arc<AtomicUsize>,
    }

    impl FakeOutput {
        fn new() -> Self {
            Self {
                fail: false,
                stall: false,
                played: Arc::new(Mutex::new(Vec::new())),
                open: Arc::new(AtomicUsize::new(0)),
            }
        }

        /// Samples of speech (not silence) played so far. A 440 Hz tone at 48 kHz has about
        /// 60 samples a second close enough to zero to count as silence.
        fn voiced(&self) -> usize {
            lock(&self.played).iter().filter(|s| s.abs() > 1e-3).count()
        }
    }

    struct FakeDevice {
        closed: Arc<AtomicBool>,
        _live: Live,
    }
    impl Drop for FakeDevice {
        fn drop(&mut self) {
            self.closed.store(true, Ordering::SeqCst);
        }
    }

    impl AudioOutput for FakeOutput {
        fn open(&self, queue: Arc<PlaybackQueue>) -> Result<(Box<dyn Send>, u32)> {
            if self.fail {
                return Err(Error::Audio("no speakers or headphones found".into()));
            }
            let closed = Arc::new(AtomicBool::new(false));
            let played = Arc::clone(&self.played);
            let stall = self.stall;
            std::thread::spawn({
                let closed = Arc::clone(&closed);
                move || {
                    // 10 ms buffers every 1 ms.
                    let mut buf = vec![0.0f32; 960];
                    while !closed.load(Ordering::SeqCst) {
                        if !stall {
                            queue.fill(&mut buf, 2, Some(Duration::from_millis(10)));
                            lock(&played).extend(buf.iter().step_by(2));
                        }
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            });
            Ok((
                Box::new(FakeDevice {
                    closed,
                    _live: Live::new(&self.open),
                }),
                48_000,
            ))
        }
    }

    type Parts = (Arc<TtsSpeaker>, Arc<FakeClient>, Arc<FakeOutput>);

    fn speaker(client: FakeClient, output: FakeOutput) -> Parts {
        let client = Arc::new(client);
        let output = Arc::new(output);
        let s = TtsSpeaker::new(
            Arc::clone(&client) as Arc<dyn SpeechClient>,
            Arc::clone(&output) as Arc<dyn AudioOutput>,
        );
        (Arc::new(s), client, output)
    }

    /// A speaker built from settings, with fake OpenAI and Piper engines.
    struct Engines {
        s: Arc<TtsSpeaker>,
        openai: Arc<FakeClient>,
        piper: Arc<FakeClient>,
        output: Arc<FakeOutput>,
    }

    fn engines(settings: &VoiceSettings, openai: FakeClient, piper: FakeClient) -> Engines {
        let openai = Arc::new(openai);
        let piper = Arc::new(piper);
        let output = Arc::new(FakeOutput::new());
        let s = TtsSpeaker::from_settings(
            settings,
            Arc::clone(&openai) as Arc<dyn SpeechClient>,
            Arc::clone(&piper) as Arc<dyn SpeechClient>,
            Arc::clone(&output) as Arc<dyn AudioOutput>,
        );
        Engines {
            s: Arc::new(s),
            openai,
            piper,
            output,
        }
    }

    /// Waits up to a second for `cond`.
    async fn until(cond: impl Fn() -> bool) {
        let started = Instant::now();
        while !cond() {
            assert!(started.elapsed() < Duration::from_secs(1), "timed out");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    // --- One engine -------------------------------------------------------------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn plays_all_of_it_then_resolves() {
        let (s, client, output) = speaker(FakeClient::new(0.5), FakeOutput::new());
        s.speak("Hello there.", "alloy").await.unwrap();
        // 0.5 s at 48 kHz.
        let voiced = output.voiced();
        assert!(
            (voiced as i64 - 24_000).abs() < 100,
            "played {voiced} samples"
        );
        assert_eq!(
            *lock(&client.calls),
            vec![("Hello there.".to_owned(), "alloy".to_owned())]
        );
        assert!(!s.is_speaking());
        assert_eq!(s.last_engine(), Some(SpeechEngine::OpenAi));
        until(|| output.open.load(Ordering::SeqCst) == 0).await;
        assert_eq!(client.live.load(Ordering::SeqCst), 0);

        let t = s.last_timings().unwrap();
        assert!(t.first_audio.unwrap() <= t.first_output.unwrap());
        assert_eq!(t.device_latency, Some(Duration::from_millis(10)));
        assert_eq!(t.stop_to_silence, None);
        assert!(s.warnings().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stop_cuts_playback_at_once() {
        let (s, _client, output) = speaker(FakeClient::new(5.0), FakeOutput::new());
        let task = tokio::spawn({
            let s = Arc::clone(&s);
            async move { s.speak("A long answer.", "alloy").await }
        });
        until(|| output.voiced() > 4_800).await;
        assert!(s.is_speaking());

        let stopped = Instant::now();
        s.stop();
        let at_stop = lock(&output.played).len();
        let result = task.await.unwrap();
        assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
        assert!(
            stopped.elapsed() < Duration::from_millis(50),
            "speak returned {:?} after stop",
            stopped.elapsed()
        );
        assert!(!s.is_speaking());

        // At most the one buffer being filled at the moment of the stop has speech in it.
        tokio::time::sleep(Duration::from_millis(20)).await;
        let late = {
            let played = lock(&output.played);
            played[at_stop.min(played.len())..]
                .iter()
                .skip(480)
                .filter(|s| s.abs() > 1e-3)
                .count()
        };
        assert_eq!(late, 0, "speech after stop");
        until(|| output.open.load(Ordering::SeqCst) == 0).await;
        // 5 s of speech were never played out.
        assert!(output.voiced() < 48_000 * 4);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stop_cancels_a_request_in_flight() {
        let mut client = FakeClient::new(1.0);
        client.hang = true;
        let (s, client, output) = speaker(client, FakeOutput::new());
        let task = tokio::spawn({
            let s = Arc::clone(&s);
            async move { s.speak("Waiting for OpenAI.", "alloy").await }
        });
        until(|| client.live.load(Ordering::SeqCst) == 1).await;
        s.stop();
        assert!(matches!(task.await.unwrap(), Err(Error::Cancelled)));
        // The request was dropped (the HTTP connection closes with it), and the device the
        // speaker opened meanwhile is closed again.
        assert_eq!(client.live.load(Ordering::SeqCst), 0);
        until(|| output.open.load(Ordering::SeqCst) == 0).await;
        assert_eq!(output.voiced(), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dropping_speak_stops_it() {
        let (s, client, output) = speaker(FakeClient::new(5.0), FakeOutput::new());
        let task = tokio::spawn({
            let s = Arc::clone(&s);
            async move { s.speak("An answer nobody waits for.", "alloy").await }
        });
        until(|| output.voiced() > 4_800).await;
        task.abort();
        let _ = task.await;
        assert!(!s.is_speaking());
        assert_eq!(client.live.load(Ordering::SeqCst), 0);
        until(|| output.open.load(Ordering::SeqCst) == 0).await;
        // stop() afterwards is harmless.
        s.stop();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_reply_stops_the_old_one() {
        let (s, client, output) = speaker(FakeClient::new(3.0), FakeOutput::new());
        let first = tokio::spawn({
            let s = Arc::clone(&s);
            async move { s.speak("First answer.", "alloy").await }
        });
        until(|| output.voiced() > 4_800).await;
        // The second request also returns 3 s, but the first must already be cancelled.
        let second = tokio::spawn({
            let s = Arc::clone(&s);
            async move { s.speak("Second answer.", "echo").await }
        });
        let first = first.await.unwrap();
        assert!(matches!(first, Err(Error::Cancelled)), "{first:?}");
        second.await.unwrap().unwrap();
        assert_eq!(lock(&client.calls).len(), 2);
        assert_eq!(lock(&client.calls)[1].1, "echo");
        until(|| output.open.load(Ordering::SeqCst) == 0).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stop_when_silent_does_nothing() {
        let (s, client, _output) = speaker(FakeClient::new(0.1), FakeOutput::new());
        s.stop();
        s.stop();
        assert!(!s.is_speaking());
        assert!(s.last_timings().is_none());
        assert!(s.last_engine().is_none());
        // Still works afterwards; an empty voice means the default.
        s.speak("Hi.", "  ").await.unwrap();
        assert_eq!(lock(&client.calls)[0].1, "alloy");
        s.stop();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn empty_text_says_nothing() {
        let (s, client, output) = speaker(FakeClient::new(0.1), FakeOutput::new());
        s.speak("  \n ", "alloy").await.unwrap();
        assert!(lock(&client.calls).is_empty());
        assert_eq!(output.open.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn request_errors_are_returned() {
        let client = FakeClient::new(0.1).failing(|| Error::MissingKey("OpenAI"));
        let (s, _client, output) = speaker(client, FakeOutput::new());
        let err = s.speak("Hi.", "alloy").await.unwrap_err();
        assert!(matches!(err, Error::MissingKey("OpenAI")), "{err:?}");
        assert!(!s.is_speaking());
        until(|| output.open.load(Ordering::SeqCst) == 0).await;

        let client = FakeClient::new(0.1).failing(|| Error::Offline("no route to host".into()));
        let (s, _, _) = speaker(client, FakeOutput::new());
        assert!(matches!(
            s.speak("Hi.", "alloy").await,
            Err(Error::Offline(_))
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stop_still_cuts_speech_left_after_an_engine_error() {
        let mut client = FakeClient::new(10.0);
        client.fail_after = Some(5.0);
        let (s, _client, output) = speaker(client, FakeOutput::new());
        let task = tokio::spawn({
            let s = Arc::clone(&s);
            async move { s.speak("A long answer.", "alloy").await }
        });
        until(|| output.voiced() > 4_800).await;
        s.stop();
        assert!(matches!(task.await.unwrap(), Err(Error::Cancelled)));
        until(|| output.open.load(Ordering::SeqCst) == 0).await;
        assert!(output.voiced() < 48_000 * 4);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_device_that_stops_taking_audio_fails_the_reply() {
        // 30 s of speech fills the 20 s read-ahead; the device never takes any of it.
        let mut output = FakeOutput::new();
        output.stall = true;
        let (s, _client, output) = speaker(FakeClient::new(30.0), output);
        let started = Instant::now();
        let err = s.speak("A very long answer.", "alloy").await.unwrap_err();
        assert!(err.to_string().contains("stopped playing"), "{err}");
        let took = started.elapsed();
        assert!(took >= STALL && took < STALL * 3, "gave up after {took:?}");
        until(|| output.open.load(Ordering::SeqCst) == 0).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn device_errors_are_returned() {
        let mut output = FakeOutput::new();
        output.fail = true;
        let (s, _, _) = speaker(FakeClient::new(0.1), output);
        let err = s.speak("Hi.", "alloy").await.unwrap_err();
        assert!(err.to_string().contains("no speakers"), "{err}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn long_answers_are_read_in_full() {
        let mut client = FakeClient::new(0.2);
        client.max_chars = 20;
        let (s, client, output) = speaker(client, FakeOutput::new());
        s.speak(
            "First sentence here. Next sentence here. Third one.",
            "alloy",
        )
        .await
        .unwrap();
        assert_eq!(
            client.texts(),
            vec!["First sentence here.", "Next sentence here.", "Third one."]
        );
        // Three 0.2 s replies, all played.
        let voiced = output.voiced();
        assert!(
            (voiced as i64 - 28_800).abs() < 150,
            "played {voiced} samples"
        );
    }

    // --- Engines and fallback ---------------------------------------------------------------

    fn settings(engine: SpeechEngine, fallback_to_piper: bool) -> VoiceSettings {
        VoiceSettings {
            engine,
            fallback_to_piper,
            ..VoiceSettings::default()
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn settings_pick_the_engine() {
        let e = engines(
            &settings(SpeechEngine::Piper, true),
            FakeClient::new(0.1),
            FakeClient::piper(0.3),
        );
        assert_eq!(e.s.engine(), SpeechEngine::Piper);
        e.s.speak("Where is the Dungeon?", "alloy").await.unwrap();
        assert!(e.openai.texts().is_empty(), "OpenAI is never used");
        assert_eq!(e.piper.texts(), vec!["Where is the Dungeon?"]);
        assert_eq!(e.s.last_engine(), Some(SpeechEngine::Piper));
        // 0.3 s from 22.05 kHz, played at 48 kHz.
        let voiced = e.output.voiced();
        assert!(
            (voiced as i64 - 14_400).abs() < 100,
            "played {voiced} samples"
        );

        let e = engines(
            &VoiceSettings::default(),
            FakeClient::new(0.1),
            FakeClient::piper(0.1),
        );
        assert_eq!(e.s.engine(), SpeechEngine::OpenAi);
        e.s.speak("Where is the Dungeon?", "coral").await.unwrap();
        assert_eq!(lock(&e.openai.calls)[0].1, "coral");
        assert!(e.piper.texts().is_empty());
        assert_eq!(e.s.last_engine(), Some(SpeechEngine::OpenAi));
        assert!(e.s.warnings().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn piper_speaks_when_openai_cannot() {
        type Failure = (&'static str, fn() -> Error);
        let failures: [Failure; 5] = [
            ("no key", || Error::MissingKey("OpenAI")),
            ("offline", || Error::Offline("dns error".into())),
            ("server error", || Error::Api {
                service: "OpenAI",
                status: 500,
                message: "server_error: oops".into(),
            }),
            ("bad key", || Error::Api {
                service: "OpenAI",
                status: 401,
                message: "invalid_api_key: Incorrect API key provided.".into(),
            }),
            ("retired model", || Error::Api {
                service: "OpenAI",
                status: 404,
                message: "model_not_found: The model `gpt-4o-mini-tts` does not exist.".into(),
            }),
        ];
        for (name, fail) in failures {
            let e = engines(
                &VoiceSettings::default(),
                FakeClient::new(0.1).failing(fail),
                FakeClient::piper(0.2),
            );
            e.s.speak("How do I beat Plantera?", "alloy")
                .await
                .unwrap_or_else(|err| panic!("{name}: {err}"));
            assert_eq!(e.openai.texts(), vec!["How do I beat Plantera?"], "{name}");
            assert_eq!(e.piper.texts(), vec!["How do I beat Plantera?"], "{name}");
            assert_eq!(e.s.last_engine(), Some(SpeechEngine::Piper), "{name}");
            let voiced = e.output.voiced();
            assert!(
                (voiced as i64 - 9_600).abs() < 100,
                "{name}: played {voiced}"
            );
            assert_eq!(e.s.warnings().len(), 1, "{name}");
            assert!(e.s.warnings()[0].contains("Piper speaks"), "{name}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn one_warning_per_session() {
        let e = engines(
            &VoiceSettings::default(),
            FakeClient::new(0.1).failing(|| Error::MissingKey("OpenAI")),
            FakeClient::piper(0.05),
        );
        for _ in 0..3 {
            e.s.speak("Hi.", "alloy").await.unwrap();
        }
        // OpenAI is tried each time (a key may have been added), Piper speaks each time, and
        // the console hears about it once.
        assert_eq!(e.openai.texts().len(), 3);
        assert_eq!(e.piper.texts().len(), 3);
        assert_eq!(e.s.warnings().len(), 1, "{:?}", e.s.warnings());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_retired_model_skips_openai_for_the_session() {
        let e = engines(
            &VoiceSettings::default(),
            FakeClient::new(0.1).failing(|| Error::Api {
                service: "OpenAI",
                status: 404,
                message: "model_not_found: The model `gpt-4o-mini-tts` does not exist.".into(),
            }),
            FakeClient::piper(0.05),
        );
        for _ in 0..3 {
            e.s.speak("Hi.", "alloy").await.unwrap();
        }
        assert_eq!(e.openai.texts().len(), 1, "OpenAI is not asked again");
        assert_eq!(e.piper.texts().len(), 3);
        assert_eq!(e.s.warnings().len(), 1);
        let warning = &e.s.warnings()[0];
        assert!(
            warning.contains("retired, or this key has no access"),
            "{warning}"
        );
        assert!(warning.contains("for the rest of the session"), "{warning}");

        let api = |status, message: &str| Error::Api {
            service: "OpenAI",
            status,
            message: message.into(),
        };
        // 404 and 410 always; a 400 only with model_not_found or retirement wording.
        assert!(model_is_gone(&api(410, "")));
        assert!(model_is_gone(&api(
            400,
            "model_not_found: The model `gpt-4o-mini-tts` was not found."
        )));
        assert!(model_is_gone(&api(
            400,
            "invalid_request_error: Model gpt-4o-mini-tts is deprecated."
        )));
        assert!(model_is_gone(&api(
            400,
            "invalid_request_error: The model gpt-4o-mini-tts has been shut down."
        )));
        assert!(!model_is_gone(&api(
            400,
            "invalid_request_error: Invalid value for 'voice'."
        )));
        assert!(!model_is_gone(&api(
            400,
            "invalid_request_error: 'speed' is not supported with this model."
        )));
        assert!(!model_is_gone(&api(
            400,
            "invalid_request_error: 'instructions' is deprecated."
        )));
        assert!(!model_is_gone(&api(500, "model overloaded")));
        assert!(!model_is_gone(&Error::MissingKey("OpenAI")));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn no_fallback_when_off_or_piper_missing() {
        let e = engines(
            &settings(SpeechEngine::OpenAi, false),
            FakeClient::new(0.1).failing(|| Error::MissingKey("OpenAI")),
            FakeClient::piper(0.1),
        );
        let err = e.s.speak("Hi.", "alloy").await.unwrap_err();
        assert!(matches!(err, Error::MissingKey("OpenAI")), "{err:?}");
        assert!(e.piper.texts().is_empty());
        assert!(e.s.warnings().is_empty());

        let mut piper = FakeClient::piper(0.1);
        piper.available = false;
        let e = engines(
            &VoiceSettings::default(),
            FakeClient::new(0.1).failing(|| Error::Offline("dns error".into())),
            piper,
        );
        let err = e.s.speak("Hi.", "alloy").await.unwrap_err();
        assert!(matches!(err, Error::Offline(_)), "{err:?}");
        assert!(e.piper.texts().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn no_fallback_after_a_stop() {
        let mut openai = FakeClient::new(1.0);
        openai.hang = true;
        let e = engines(&VoiceSettings::default(), openai, FakeClient::piper(1.0));
        let task = tokio::spawn({
            let s = Arc::clone(&e.s);
            async move { s.speak("Waiting for OpenAI.", "alloy").await }
        });
        until(|| e.openai.live.load(Ordering::SeqCst) == 1).await;
        e.s.stop();
        assert!(matches!(task.await.unwrap(), Err(Error::Cancelled)));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(e.piper.texts().is_empty());
        assert_eq!(e.output.voiced(), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn no_fallback_once_openai_audio_started_or_for_device_errors() {
        // The connection drops after 0.5 s of a 2 s reply: what arrived plays out, then the
        // error is returned, and Piper does not repeat the reply.
        let mut openai = FakeClient::new(2.0);
        openai.fail_after = Some(0.5);
        let e = engines(&VoiceSettings::default(), openai, FakeClient::piper(0.1));
        let err = e.s.speak("Hi.", "alloy").await.unwrap_err();
        assert!(matches!(err, Error::Offline(_)), "{err:?}");
        let voiced = e.output.voiced();
        assert!(
            (voiced as i64 - 24_000).abs() < 100,
            "played {voiced} samples"
        );
        assert!(
            e.piper.texts().is_empty(),
            "the reply is not repeated by Piper"
        );

        let openai = Arc::new(FakeClient::new(0.1));
        let piper = Arc::new(FakeClient::piper(0.1));
        let mut output = FakeOutput::new();
        output.fail = true;
        let s = TtsSpeaker::from_settings(
            &VoiceSettings::default(),
            Arc::clone(&openai) as Arc<dyn SpeechClient>,
            Arc::clone(&piper) as Arc<dyn SpeechClient>,
            Arc::new(output),
        );
        assert!(matches!(
            s.speak("Hi.", "alloy").await,
            Err(Error::Audio(_))
        ));
        assert!(piper.texts().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stop_cuts_a_fallback_reply() {
        let e = engines(
            &VoiceSettings::default(),
            FakeClient::new(1.0).failing(|| Error::MissingKey("OpenAI")),
            FakeClient::piper(5.0),
        );
        let task = tokio::spawn({
            let s = Arc::clone(&e.s);
            async move { s.speak("A long guide answer.", "alloy").await }
        });
        until(|| e.output.voiced() > 4_800).await;
        assert_eq!(e.s.last_engine(), Some(SpeechEngine::Piper));
        let stopped = Instant::now();
        e.s.stop();
        assert!(matches!(task.await.unwrap(), Err(Error::Cancelled)));
        assert!(stopped.elapsed() < Duration::from_millis(50));
        // Piper's process (here its stream) is gone, and so is the device.
        assert_eq!(e.piper.live.load(Ordering::SeqCst), 0);
        until(|| e.output.open.load(Ordering::SeqCst) == 0).await;
        assert!(e.output.voiced() < 48_000 * 4);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_missing_piper_voice_is_reported() {
        let mut piper = FakeClient::piper(0.1).failing(|| {
            Error::Audio("the Piper voice en_US-ljspeech-medium is not downloaded".into())
        });
        piper.available = false;
        let e = engines(
            &settings(SpeechEngine::Piper, true),
            FakeClient::new(0.1),
            piper,
        );
        let err = e.s.speak("Hi.", "alloy").await.unwrap_err();
        assert!(err.to_string().contains("not downloaded"), "{err}");
        assert!(
            e.openai.texts().is_empty(),
            "engine = piper never uses OpenAI"
        );
    }
}
