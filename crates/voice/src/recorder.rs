//! Microphone capture (PLAN step 12).
//!
//! The app calls [`Recorder::start`] on key-down, then [`Recorder::cancel`] if the press was a
//! tap or [`Recorder::stop`] when a hold is released. The input stream is opened in `start` and
//! closed in `stop` / `cancel`, so the microphone is only in use while the key is down.
//!
//! The audio callback only downmixes to mono and appends to a buffer; resampling to 16 kHz
//! happens once, in `stop`.

use std::sync::{Arc, Mutex, MutexGuard};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};
use wikihelp_core::{AudioClip, Error, Recorder, Result, WHISPER_SAMPLE_RATE};

use crate::audio;

/// Longest recording kept; audio after this is dropped (a stuck key must not fill memory).
/// Whisper reads 30-second windows, and a question takes a few seconds.
pub const MAX_RECORDING_SECS: u32 = 30;

/// `true` if a clip from [`MicRecorder`]'s `stop` reached [`MAX_RECORDING_SECS`]. Such a
/// recording is discarded, never sent (PLAN: "Recording too long — try again.").
pub fn reached_recording_cap(clip: &AudioClip) -> bool {
    clip.duration_ms() >= u64::from(MAX_RECORDING_SECS) * 1000
}

/// Names of the input devices, for the settings screen. Pass one of these as
/// `Settings::microphone`.
pub fn list_microphones() -> Result<Vec<String>> {
    let host = cpal::default_host();
    let devices = host.input_devices().map_err(audio_err)?;
    Ok(devices.filter_map(|d| device_name(&d)).collect())
}

/// Name of the system's default input device, if there is one.
pub fn default_microphone() -> Option<String> {
    cpal::default_host()
        .default_input_device()
        .and_then(|d| device_name(&d))
}

/// [`Recorder`] on a microphone (cpal, WASAPI shared mode on Windows).
pub struct MicRecorder {
    source: Box<dyn Source>,
    active: Mutex<Option<Capture>>,
}

/// Where audio comes from: the cpal device in the app, a fake in tests.
trait Source: Send + Sync {
    /// Opens and starts a stream that appends mono samples to `sink` until the returned handle
    /// is dropped. Returns the handle and the sample rate of the samples.
    fn open(&self, sink: &Arc<Mutex<Buffer>>) -> Result<(Box<dyn Send>, u32)>;
    fn name(&self) -> &str;
    /// (sample rate, channels, sample format) of the device.
    fn format(&self) -> (u32, u16, String);
}

/// An open input stream and the buffer its callback fills.
struct Capture {
    _stream: Box<dyn Send>,
    buffer: Arc<Mutex<Buffer>>,
    sample_rate: u32,
}

#[derive(Default)]
struct Buffer {
    /// Mono samples at the source's rate.
    samples: Vec<f32>,
    max_len: usize,
    /// First stream error reported by the backend (e.g. the device was unplugged).
    error: Option<String>,
}

impl Buffer {
    /// Empties the buffer for a new recording. The whole capacity is reserved up front so the
    /// audio callback never reallocates (30 s at 48 kHz is 5.8 MB; untouched pages cost no RAM).
    fn prepare(&mut self, sample_rate: u32) {
        self.max_len = (sample_rate * MAX_RECORDING_SECS) as usize;
        self.samples = Vec::with_capacity(self.max_len);
        self.error = None;
    }
}

impl MicRecorder {
    /// Picks the input device: `microphone` is a name from [`list_microphones`]; `None` uses
    /// the system default (which follows the system setting each time a recording starts).
    /// Fails if the named device is not present or there is no input device at all; the caller
    /// may retry with `None`. Does not open the microphone.
    pub fn new(microphone: Option<&str>) -> Result<Self> {
        Ok(Self::with_source(Box::new(CpalSource::new(microphone)?)))
    }

    fn with_source(source: Box<dyn Source>) -> Self {
        Self {
            source,
            active: Mutex::new(None),
        }
    }

    /// Name of the device this recorder uses.
    pub fn device_name(&self) -> &str {
        self.source.name()
    }

    /// Native format of the device: (sample rate, channels, sample format).
    pub fn device_format(&self) -> (u32, u16, String) {
        self.source.format()
    }

    /// `true` between `start` and `stop` / `cancel`.
    pub fn is_recording(&self) -> bool {
        lock(&self.active).is_some()
    }

    /// Audio captured so far in the current recording, in milliseconds (0 when idle).
    pub fn recorded_ms(&self) -> u64 {
        lock(&self.active).as_ref().map_or(0, |c| {
            let n = lock(&c.buffer).samples.len() as u64;
            n * 1000 / u64::from(c.sample_rate.max(1))
        })
    }
}

impl Recorder for MicRecorder {
    fn start(&self) -> Result<()> {
        let mut active = lock(&self.active);
        // Restart: close any stream still open and drop its audio.
        *active = None;
        let buffer = Arc::new(Mutex::new(Buffer::default()));
        let (stream, sample_rate) = self.source.open(&buffer)?;
        *active = Some(Capture {
            _stream: stream,
            buffer,
            sample_rate,
        });
        Ok(())
    }

    fn stop(&self) -> Result<AudioClip> {
        let capture = lock(&self.active)
            .take()
            .ok_or_else(|| Error::Audio("stop called while not recording".into()))?;
        let Capture {
            _stream: stream,
            buffer,
            sample_rate,
        } = capture;
        // Closing the stream ends the callbacks, so the buffer is ours alone afterwards.
        drop(stream);
        let Buffer { samples, error, .. } = std::mem::take(&mut *lock(&buffer));
        if samples.is_empty()
            && let Some(error) = error
        {
            return Err(Error::Audio(format!("microphone stream failed: {error}")));
        }
        let samples = audio::resample(samples, sample_rate, WHISPER_SAMPLE_RATE)?;
        // Key-up: a CPU transcription of this clip measures the load from here (cpu_load.rs).
        crate::cpu_load::mark();
        Ok(AudioClip {
            samples,
            sample_rate: WHISPER_SAMPLE_RATE,
        })
    }

    fn cancel(&self) {
        // Dropping the capture closes the stream and frees its audio.
        lock(&self.active).take();
    }
}

/// A cpal input device.
struct CpalSource {
    device: cpal::Device,
    name: String,
    /// Stream format, read from the device at construction and refreshed if opening fails
    /// (e.g. the system default device changed to one with a different format).
    config: Mutex<cpal::SupportedStreamConfig>,
}

impl CpalSource {
    fn new(microphone: Option<&str>) -> Result<Self> {
        let host = cpal::default_host();
        let device = match microphone {
            None => host
                .default_input_device()
                .ok_or_else(|| Error::Audio("no microphone found".into()))?,
            Some(wanted) => host
                .input_devices()
                .map_err(audio_err)?
                .find(|d| device_name(d).as_deref() == Some(wanted))
                .ok_or_else(|| Error::Audio(format!("microphone \"{wanted}\" not found")))?,
        };
        let name = device_name(&device)
            .ok_or_else(|| Error::Audio("the microphone is not available".into()))?;
        let config = device.default_input_config().map_err(audio_err)?;
        Ok(Self {
            device,
            name,
            config: Mutex::new(config),
        })
    }

    fn open_with(
        &self,
        config: &cpal::SupportedStreamConfig,
        sink: &Arc<Mutex<Buffer>>,
    ) -> Result<cpal::Stream> {
        lock(sink).prepare(config.sample_rate());
        let channels = usize::from(config.channels());
        let stream_config = config.config();
        let stream = match config.sample_format() {
            SampleFormat::F32 => self.build::<f32>(stream_config, channels, sink),
            SampleFormat::I16 => self.build::<i16>(stream_config, channels, sink),
            SampleFormat::I32 => self.build::<i32>(stream_config, channels, sink),
            SampleFormat::U16 => self.build::<u16>(stream_config, channels, sink),
            SampleFormat::U8 => self.build::<u8>(stream_config, channels, sink),
            SampleFormat::I8 => self.build::<i8>(stream_config, channels, sink),
            SampleFormat::I24 => self.build::<cpal::I24>(stream_config, channels, sink),
            SampleFormat::I64 => self.build::<i64>(stream_config, channels, sink),
            SampleFormat::U24 => self.build::<cpal::U24>(stream_config, channels, sink),
            SampleFormat::U32 => self.build::<u32>(stream_config, channels, sink),
            SampleFormat::U64 => self.build::<u64>(stream_config, channels, sink),
            SampleFormat::F64 => self.build::<f64>(stream_config, channels, sink),
            other => {
                return Err(Error::Audio(format!(
                    "unsupported microphone sample format {other}"
                )));
            }
        }?;
        stream.play().map_err(audio_err)?;
        Ok(stream)
    }

    fn build<T>(
        &self,
        config: cpal::StreamConfig,
        channels: usize,
        sink: &Arc<Mutex<Buffer>>,
    ) -> Result<cpal::Stream>
    where
        T: SizedSample + Send + 'static,
        f32: FromSample<T>,
    {
        let data_sink = Arc::clone(sink);
        let error_sink = Arc::clone(sink);
        self.device
            .build_input_stream::<T, _, _>(
                config,
                move |data: &[T], _: &cpal::InputCallbackInfo| {
                    let mut b = lock(&data_sink);
                    let max_len = b.max_len;
                    audio::push_mono(&mut b.samples, data, channels, max_len);
                },
                move |err| {
                    lock(&error_sink).error.get_or_insert(err.to_string());
                },
                None,
            )
            .map_err(audio_err)
    }
}

impl Source for CpalSource {
    fn open(&self, sink: &Arc<Mutex<Buffer>>) -> Result<(Box<dyn Send>, u32)> {
        let config = *lock(&self.config);
        match self.open_with(&config, sink) {
            Ok(stream) => Ok((Box::new(stream), config.sample_rate())),
            Err(first) => {
                // The cached format may be stale (default device switched, format changed in
                // the sound settings). Re-read it once and retry; if that fails too, report
                // the original error.
                let Ok(fresh) = self.device.default_input_config() else {
                    return Err(first);
                };
                if fresh == config {
                    return Err(first);
                }
                let Ok(stream) = self.open_with(&fresh, sink) else {
                    return Err(first);
                };
                *lock(&self.config) = fresh;
                Ok((Box::new(stream), fresh.sample_rate()))
            }
        }
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn format(&self) -> (u32, u16, String) {
        let c = *lock(&self.config);
        (c.sample_rate(), c.channels(), c.sample_format().to_string())
    }
}

/// Display name of a device, or `None` if it has gone away. (cpal's `Display` impl returns a
/// formatting error in that case, which would make `to_string` panic.)
fn device_name(device: &cpal::Device) -> Option<String> {
    device.description().ok().map(|d| d.name().to_string())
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
    use std::f32::consts::TAU;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Pretends to be a 48 kHz stereo device: each `open` "captures" `seconds` of a 300 Hz tone
    /// right away, as the callback would, and counts open streams.
    struct FakeSource {
        seconds: f32,
        fail_open: bool,
        stream_error: Option<&'static str>,
        open_streams: Arc<AtomicUsize>,
        opens: AtomicUsize,
    }

    struct FakeStream(Arc<AtomicUsize>);
    impl Drop for FakeStream {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl FakeSource {
        fn new(seconds: f32) -> Self {
            Self {
                seconds,
                fail_open: false,
                stream_error: None,
                open_streams: Arc::new(AtomicUsize::new(0)),
                opens: AtomicUsize::new(0),
            }
        }
    }

    impl Source for FakeSource {
        fn open(&self, sink: &Arc<Mutex<Buffer>>) -> Result<(Box<dyn Send>, u32)> {
            if self.fail_open {
                return Err(Error::Audio("device busy".into()));
            }
            let n = self.opens.fetch_add(1, Ordering::SeqCst);
            let rate = 48_000;
            let mut b = lock(sink);
            b.prepare(rate);
            let frames = (rate as f32 * self.seconds) as usize;
            // Each open gets a different level, so a test can tell recordings apart.
            let level = 0.1 * (n + 1) as f32;
            let stereo: Vec<f32> = (0..frames)
                .flat_map(|i| {
                    let s = level * (TAU * 300.0 * i as f32 / rate as f32).sin();
                    [s, s]
                })
                .collect();
            let max_len = b.max_len;
            audio::push_mono(&mut b.samples, &stereo, 2, max_len);
            if let Some(e) = self.stream_error {
                b.error = Some(e.into());
            }
            self.open_streams.fetch_add(1, Ordering::SeqCst);
            Ok((Box::new(FakeStream(Arc::clone(&self.open_streams))), rate))
        }
        fn name(&self) -> &str {
            "fake"
        }
        fn format(&self) -> (u32, u16, String) {
            (48_000, 2, "f32".into())
        }
    }

    fn recorder(source: FakeSource) -> (MicRecorder, Arc<AtomicUsize>) {
        let open = Arc::clone(&source.open_streams);
        (MicRecorder::with_source(Box::new(source)), open)
    }

    fn peak(clip: &AudioClip) -> f32 {
        clip.samples.iter().fold(0.0, |m, s| m.max(s.abs()))
    }

    #[test]
    fn stop_returns_16k_mono_and_closes_the_stream() {
        let (rec, open) = recorder(FakeSource::new(1.5));
        assert_eq!(rec.recorded_ms(), 0);
        rec.start().unwrap();
        assert!(rec.is_recording());
        assert_eq!(rec.recorded_ms(), 1_500);
        assert_eq!(open.load(Ordering::SeqCst), 1);
        #[cfg(windows)]
        let before_stop = std::time::Instant::now();
        let clip = rec.stop().unwrap();
        // Key-up starts the CPU-load reading for this clip's transcription.
        #[cfg(windows)]
        assert!(crate::cpu_load::marked_since(before_stop));
        assert_eq!(open.load(Ordering::SeqCst), 0);
        assert!(!rec.is_recording());
        assert_eq!(rec.recorded_ms(), 0);
        assert_eq!(clip.sample_rate, WHISPER_SAMPLE_RATE);
        assert!((clip.duration_ms() as i64 - 1_500).abs() <= 1);
        assert!((peak(&clip) - 0.1).abs() < 0.01);
    }

    #[test]
    fn cancel_discards_and_closes() {
        let (rec, open) = recorder(FakeSource::new(0.2));
        rec.start().unwrap();
        rec.cancel();
        assert_eq!(open.load(Ordering::SeqCst), 0);
        assert!(!rec.is_recording());
        // Nothing left to stop.
        assert!(matches!(rec.stop(), Err(Error::Audio(_))));
        // Cancel when idle is harmless.
        rec.cancel();
    }

    #[test]
    fn start_while_recording_restarts() {
        let (rec, open) = recorder(FakeSource::new(1.0));
        rec.start().unwrap();
        rec.start().unwrap();
        assert_eq!(open.load(Ordering::SeqCst), 1, "old stream closed");
        let clip = rec.stop().unwrap();
        // Only the second recording (level 0.2) is returned.
        assert!((peak(&clip) - 0.2).abs() < 0.01, "peak {}", peak(&clip));
        assert!((clip.duration_ms() as i64 - 1_000).abs() <= 1);
    }

    #[test]
    fn whole_buffer_is_reserved_up_front() {
        let mut b = Buffer::default();
        b.prepare(48_000);
        assert_eq!(b.max_len, 48_000 * MAX_RECORDING_SECS as usize);
        assert!(b.samples.capacity() >= b.max_len);
    }

    #[test]
    fn recording_is_capped() {
        let (rec, _) = recorder(FakeSource::new(MAX_RECORDING_SECS as f32 + 2.0));
        rec.start().unwrap();
        let clip = rec.stop().unwrap();
        assert_eq!(clip.duration_ms(), u64::from(MAX_RECORDING_SECS) * 1000);
        assert!(reached_recording_cap(&clip));

        // Just under the cap is a question.
        let (rec, _) = recorder(FakeSource::new(MAX_RECORDING_SECS as f32 - 0.1));
        rec.start().unwrap();
        assert!(!reached_recording_cap(&rec.stop().unwrap()));
    }

    #[test]
    fn open_failure_leaves_recorder_idle() {
        let mut source = FakeSource::new(1.0);
        source.fail_open = true;
        let (rec, _) = recorder(source);
        assert!(rec.start().is_err());
        assert!(!rec.is_recording());
    }

    #[test]
    fn stream_error_without_audio_is_reported() {
        let mut source = FakeSource::new(0.0);
        source.stream_error = Some("device unplugged");
        let (rec, _) = recorder(source);
        rec.start().unwrap();
        let err = rec.stop().unwrap_err().to_string();
        assert!(err.contains("device unplugged"), "{err}");

        // With audio captured before the error, the audio wins.
        let mut source = FakeSource::new(0.5);
        source.stream_error = Some("device unplugged");
        let (rec, _) = recorder(source);
        rec.start().unwrap();
        assert_eq!(rec.stop().unwrap().duration_ms(), 500);
    }
}
