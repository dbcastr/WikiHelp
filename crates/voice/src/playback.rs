//! Speech playback on the default output device (PLAN step 15).
//!
//! A [`PlaybackQueue`] sits between the network and the sound card: the speaker pushes
//! resampled audio in as it arrives, and the output callback takes it out. Stopping sets a flag
//! the callback reads first, so the next buffer the device asks for is silence; with Windows'
//! usual 10 ms buffers the sound stops within a few tens of milliseconds, before the device is
//! even closed.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample};
use tokio::sync::Notify;
use wikihelp_core::{Error, Result};

/// Where speech is played: the default output device in the app, a fake in tests.
pub trait AudioOutput: Send + Sync {
    /// Opens the device and starts playing from `queue` (silence while it is empty). Returns a
    /// handle that closes the device when dropped, and the device's sample rate, which the
    /// queue's samples must be in. Blocking: opening a device takes tens of milliseconds.
    fn open(&self, queue: Arc<PlaybackQueue>) -> Result<(Box<dyn Send>, u32)>;
}

/// Timings of one spoken reply, for the latency checks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SpeechTimings {
    /// From `speak` to the first audio from the speech service.
    pub first_audio: Option<Duration>,
    /// From `speak` to the first speech handed to the output device.
    pub first_output: Option<Duration>,
    /// How far ahead of the speakers the device's buffer runs, as its driver reports it.
    pub device_latency: Option<Duration>,
    /// From `stop` to the output device being handed silence.
    pub stop_to_silence: Option<Duration>,
}

/// Mono audio waiting to be played, shared by the speaker and the output callback.
pub struct PlaybackQueue {
    stopped: AtomicBool,
    state: Mutex<QueueState>,
    /// Woken when playback has drained or the device failed.
    done: Notify,
    created: Instant,
}

#[derive(Default)]
struct QueueState {
    samples: VecDeque<f32>,
    /// No more samples will be pushed.
    finished: bool,
    /// Silence to play after the last sample before counting as drained, so the end of the
    /// speech has left the device's buffer.
    tail_frames: usize,
    silence_after_end: usize,
    drained: bool,
    /// The device reported an error (e.g. it was unplugged).
    error: Option<String>,
    first_audio: Option<Instant>,
    first_output: Option<Instant>,
    device_latency: Option<Duration>,
    stop_requested: Option<Instant>,
    silenced: Option<Instant>,
}

impl Default for PlaybackQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl PlaybackQueue {
    pub fn new() -> Self {
        Self {
            stopped: AtomicBool::new(false),
            state: Mutex::new(QueueState::default()),
            done: Notify::new(),
            created: Instant::now(),
        }
    }

    /// Makes room for `samples` queued samples up front, so [`Self::push`] doesn't reallocate
    /// (and hold up the audio callback) while that many or fewer are waiting.
    pub fn reserve(&self, samples: usize) {
        let mut s = lock(&self.state);
        let more = samples.saturating_sub(s.samples.len());
        s.samples.reserve(more);
    }

    /// Adds samples at the device's rate. Ignored after [`Self::stop`].
    pub fn push(&self, samples: &[f32]) {
        if !self.is_stopped() {
            lock(&self.state).samples.extend(samples);
        }
    }

    /// Samples waiting to be played.
    pub fn buffered(&self) -> usize {
        lock(&self.state).samples.len()
    }

    /// No more samples are coming. Drained once they have played, followed by `tail_frames`
    /// of silence.
    pub fn finish(&self, tail_frames: usize) {
        let mut s = lock(&self.state);
        s.finished = true;
        s.tail_frames = tail_frames;
    }

    /// Silences playback from the next device buffer on, and drops what is queued.
    pub fn stop(&self) {
        self.silence(true);
    }

    /// Like [`Self::stop`], without counting as a stop in the timings (clean-up after an
    /// error or the end).
    pub(crate) fn halt(&self) {
        self.silence(false);
    }

    fn silence(&self, count_as_stop: bool) {
        // The callback reads the flag before the lock, so it goes silent even while this waits.
        self.stopped.store(true, Ordering::Release);
        let queued = {
            let mut s = lock(&self.state);
            if count_as_stop {
                s.stop_requested.get_or_insert_with(Instant::now);
            }
            std::mem::take(&mut s.samples)
        };
        // Freed after unlocking: up to a few MB, which the callback must not wait for.
        drop(queued);
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// Records a device error; [`Self::drained`] then fails.
    pub fn fail(&self, error: String) {
        lock(&self.state).error.get_or_insert(error);
        self.done.notify_one();
    }

    /// Fails if the device reported an error.
    pub fn check(&self) -> Result<()> {
        match &lock(&self.state).error {
            Some(e) => Err(Error::Audio(format!("audio output failed: {e}"))),
            None => Ok(()),
        }
    }

    /// Notes that the first audio arrived from the speech service (for the timings).
    pub(crate) fn note_audio(&self) {
        lock(&self.state)
            .first_audio
            .get_or_insert_with(Instant::now);
    }

    /// Resolves once everything pushed has played after [`Self::finish`]; fails if the device
    /// reports an error first.
    pub async fn drained(&self) -> Result<()> {
        loop {
            // Notify keeps a wake-up sent before this wait starts, so none is lost.
            let woken = self.done.notified();
            {
                let s = lock(&self.state);
                if let Some(e) = &s.error {
                    return Err(Error::Audio(format!("audio output failed: {e}")));
                }
                if s.drained {
                    return Ok(());
                }
            }
            woken.await;
        }
    }

    /// Fills one device buffer of `channels` interleaved channels: queued speech on the first
    /// two channels (the front pair), silence on the rest and once the queue is empty or
    /// stopped. Called from the device's audio callback; `latency` is how far ahead of the
    /// speakers this buffer is, if the driver says.
    pub fn fill<T>(&self, out: &mut [T], channels: usize, latency: Option<Duration>)
    where
        T: Sample + FromSample<f32>,
    {
        let channels = channels.max(1);
        if self.is_stopped() {
            out.fill(T::EQUILIBRIUM);
            let mut s = lock(&self.state);
            if s.stop_requested.is_some() && s.silenced.is_none() {
                s.silenced = Some(Instant::now());
            }
            return;
        }
        let mut s = lock(&self.state);
        if latency.is_some() {
            s.device_latency = latency;
        }
        let mut written = 0;
        for frame in out.chunks_exact_mut(channels) {
            let Some(v) = s.samples.pop_front() else {
                break;
            };
            let v = T::from_sample(v);
            for (i, c) in frame.iter_mut().enumerate() {
                *c = if i < 2 { v } else { T::EQUILIBRIUM };
            }
            written += 1;
        }
        out[written * channels..].fill(T::EQUILIBRIUM);
        if written > 0 && s.first_output.is_none() {
            s.first_output = Some(Instant::now());
        }
        if s.finished && s.samples.is_empty() && !s.drained {
            s.silence_after_end += out.len() / channels - written;
            if s.silence_after_end >= s.tail_frames {
                s.drained = true;
                drop(s);
                self.done.notify_one();
            }
        }
    }

    /// Timings so far, measured from when the queue was made (the start of `speak`).
    pub fn timings(&self) -> SpeechTimings {
        let s = lock(&self.state);
        let since = |t: Option<Instant>| t.map(|t| t.saturating_duration_since(self.created));
        SpeechTimings {
            first_audio: since(s.first_audio),
            first_output: since(s.first_output),
            device_latency: s.device_latency,
            stop_to_silence: s
                .stop_requested
                .zip(s.silenced)
                .map(|(stop, silent)| silent.saturating_duration_since(stop)),
        }
    }
}

/// The system's default output device, looked up on every reply so speech follows the device
/// chosen in Windows (e.g. a headset plugged in mid-game).
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultOutput;

/// Name of the system's default output device, if there is one.
pub fn default_speaker() -> Option<String> {
    cpal::default_host()
        .default_output_device()
        .and_then(|d| d.description().ok())
        .map(|d| d.name().to_string())
}

/// (sample rate, channels, sample format) of the default output device.
pub fn default_speaker_format() -> Option<(u32, u16, String)> {
    let config = cpal::default_host()
        .default_output_device()?
        .default_output_config()
        .ok()?;
    Some((
        config.sample_rate(),
        config.channels(),
        config.sample_format().to_string(),
    ))
}

impl AudioOutput for DefaultOutput {
    fn open(&self, queue: Arc<PlaybackQueue>) -> Result<(Box<dyn Send>, u32)> {
        let device = cpal::default_host()
            .default_output_device()
            .ok_or_else(|| Error::Audio("no speakers or headphones found".into()))?;
        let config = device.default_output_config().map_err(audio_err)?;
        let rate = config.sample_rate();
        let channels = usize::from(config.channels());
        let stream_config = config.config();
        let stream = match config.sample_format() {
            SampleFormat::F32 => build::<f32>(&device, stream_config, channels, queue),
            SampleFormat::I16 => build::<i16>(&device, stream_config, channels, queue),
            SampleFormat::I32 => build::<i32>(&device, stream_config, channels, queue),
            SampleFormat::U16 => build::<u16>(&device, stream_config, channels, queue),
            SampleFormat::U8 => build::<u8>(&device, stream_config, channels, queue),
            SampleFormat::I8 => build::<i8>(&device, stream_config, channels, queue),
            SampleFormat::I24 => build::<cpal::I24>(&device, stream_config, channels, queue),
            SampleFormat::I64 => build::<i64>(&device, stream_config, channels, queue),
            SampleFormat::U24 => build::<cpal::U24>(&device, stream_config, channels, queue),
            SampleFormat::U32 => build::<u32>(&device, stream_config, channels, queue),
            SampleFormat::U64 => build::<u64>(&device, stream_config, channels, queue),
            SampleFormat::F64 => build::<f64>(&device, stream_config, channels, queue),
            other => {
                return Err(Error::Audio(format!(
                    "unsupported speaker sample format {other}"
                )));
            }
        }?;
        stream.play().map_err(audio_err)?;
        Ok((Box::new(stream), rate))
    }
}

fn build<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    channels: usize,
    queue: Arc<PlaybackQueue>,
) -> Result<cpal::Stream>
where
    T: SizedSample + FromSample<f32> + Send + 'static,
{
    let errors = Arc::clone(&queue);
    device
        .build_output_stream::<T, _, _>(
            config,
            move |data: &mut [T], info: &cpal::OutputCallbackInfo| {
                let t = info.timestamp();
                queue.fill(
                    data,
                    channels,
                    t.playback.checked_duration_since(t.callback),
                );
            },
            move |err| errors.fail(err.to_string()),
            None,
        )
        .map_err(audio_err)
}

fn audio_err(e: cpal::Error) -> Error {
    Error::Audio(e.to_string())
}

/// Locks a mutex, ignoring poisoning: the guarded data stays valid even if a holder panicked.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_front_pair_then_silence() {
        let q = PlaybackQueue::new();
        q.push(&[0.5, -0.25]);
        let mut out = [9.0f32; 12];
        q.fill(&mut out, 4, None);
        assert_eq!(
            out,
            [
                0.5, 0.5, 0.0, 0.0, -0.25, -0.25, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0
            ]
        );
        // Mono devices get the one channel.
        q.push(&[0.1]);
        let mut mono = [9.0f32; 2];
        q.fill(&mut mono, 1, None);
        assert_eq!(mono, [0.1, 0.0]);
        // Integer devices: silence is the format's midpoint.
        q.push(&[1.0]);
        let mut u = [0u16; 4];
        q.fill(&mut u, 2, None);
        assert_eq!(u[0], u16::MAX);
        assert_eq!(u[2], 32_768);
    }

    #[test]
    fn stop_silences_the_next_buffer() {
        let q = PlaybackQueue::new();
        q.push(&vec![0.5; 48_000]);
        let mut out = vec![0.0f32; 960];
        q.fill(&mut out, 2, Some(Duration::from_millis(12)));
        assert!(out.iter().all(|&s| s == 0.5));

        q.stop();
        assert!(q.is_stopped());
        q.fill(&mut out, 2, None);
        assert!(out.iter().all(|&s| s == 0.0), "audio after stop");
        assert_eq!(q.buffered(), 0);
        // Nothing more is queued after a stop.
        q.push(&[0.5; 10]);
        assert_eq!(q.buffered(), 0);

        let t = q.timings();
        assert!(t.first_output.is_some());
        assert_eq!(t.device_latency, Some(Duration::from_millis(12)));
        assert!(t.stop_to_silence.unwrap() < Duration::from_millis(50));
    }

    #[test]
    fn reserved_room_is_kept_until_stop() {
        let q = PlaybackQueue::new();
        q.reserve(48_000);
        let room = lock(&q.state).samples.capacity();
        assert!(room >= 48_000);
        q.push(&vec![0.5; 40_000]);
        q.fill(&mut vec![0.0f32; 2_000], 2, None);
        q.push(&vec![0.5; 8_000]);
        assert_eq!(lock(&q.state).samples.capacity(), room, "no reallocation");
        q.stop();
        assert_eq!(lock(&q.state).samples.capacity(), 0, "freed on stop");
    }

    #[test]
    fn halt_is_not_counted_as_a_stop() {
        let q = PlaybackQueue::new();
        q.halt();
        q.fill(&mut [0.0f32; 4], 2, None);
        assert!(q.is_stopped());
        assert_eq!(q.timings().stop_to_silence, None);
    }

    #[tokio::test]
    async fn drains_after_the_tail() {
        let q = Arc::new(PlaybackQueue::new());
        q.push(&[0.5; 100]);
        q.finish(150);
        let mut out = [0.0f32; 100];
        q.fill(&mut out, 1, None); // the speech
        q.fill(&mut out, 1, None); // 100 frames of tail
        assert!(!lock(&q.state).drained);
        q.fill(&mut out, 1, None); // 200 frames of tail
        tokio::time::timeout(Duration::from_secs(1), q.drained())
            .await
            .expect("drained")
            .unwrap();
    }

    #[tokio::test]
    async fn device_error_ends_the_wait() {
        let q = Arc::new(PlaybackQueue::new());
        q.finish(0);
        let waiter = tokio::spawn({
            let q = Arc::clone(&q);
            async move { q.drained().await }
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        q.fail("device unplugged".into());
        let err = waiter.await.unwrap().unwrap_err().to_string();
        assert!(err.contains("device unplugged"), "{err}");
        assert!(q.check().is_err());
    }
}
