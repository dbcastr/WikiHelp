//! Pure signal helpers shared by the recorder and the transcriber: downmixing captured frames to
//! mono, resampling to Whisper's 16 kHz, and a level check that tells silence from speech.
//! No device or model is needed, so all of it is unit-tested with synthetic signals.

use cpal::{FromSample, Sample};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler};
use wikihelp_core::{Error, Result};

/// Appends interleaved `frames` (any cpal sample type, `channels` per frame) to `out` as mono
/// `f32`, averaging the channels. Stops once `out` holds `max_len` samples, and ignores a
/// trailing partial frame. Runs in the audio callback, so it never allocates beyond `out`'s
/// growth.
pub fn push_mono<T>(out: &mut Vec<f32>, frames: &[T], channels: usize, max_len: usize)
where
    T: Sample,
    f32: FromSample<T>,
{
    let channels = channels.max(1);
    let room = max_len.saturating_sub(out.len());
    let scale = 1.0 / channels as f32;
    out.extend(
        frames
            .chunks_exact(channels)
            .take(room)
            .map(|frame| frame.iter().map(|&s| f32::from_sample(s)).sum::<f32>() * scale),
    );
}

/// Resamples mono audio from `from_rate` to `to_rate` with rubato's FFT resampler (fixed ratio,
/// anti-aliased). The resampler's start-up delay is trimmed, so the output lines up with the
/// input and has `len * to_rate / from_rate` samples (rounded up).
pub fn resample(samples: Vec<f32>, from_rate: u32, to_rate: u32) -> Result<Vec<f32>> {
    if from_rate == to_rate || samples.is_empty() {
        return Ok(samples);
    }
    if from_rate == 0 || to_rate == 0 {
        return Err(Error::Audio(format!(
            "cannot resample from {from_rate} Hz to {to_rate} Hz"
        )));
    }
    let audio_err = |e: &dyn std::fmt::Display| Error::Audio(format!("resampling: {e}"));
    let mut resampler = Fft::<f32>::new(
        from_rate as usize,
        to_rate as usize,
        RESAMPLE_CHUNK,
        1,
        FixedSync::Input,
    )
    .map_err(|e| audio_err(&e))?;
    let input = InterleavedSlice::new(&samples[..], 1, samples.len()).map_err(|e| audio_err(&e))?;
    let output = resampler
        .process_all(&input, samples.len(), None)
        .map_err(|e| audio_err(&e))?;
    Ok(output.take_data())
}

/// Input chunk for the FFT resampler. About 20 ms at 48 kHz; rubato splits it into sub-chunks.
const RESAMPLE_CHUNK: usize = 1024;

/// Input chunk for [`StreamResampler`]: 20 ms at 24 kHz, so output starts soon after input.
const STREAM_CHUNK: usize = 480;

/// Resamples mono audio that arrives in pieces (speech streaming from the network) without
/// waiting for the end. Output lags input by at most one 480-frame chunk; [`Self::finish`]
/// flushes the rest. In total the output has `len * to_rate / from_rate` samples (rounded up)
/// and lines up with the input, as with [`resample`].
pub struct StreamResampler {
    /// `None` when the rates are equal.
    inner: Option<Fft<f32>>,
    /// Input not yet processed (less than one chunk after each `push`).
    pending: Vec<f32>,
    /// Output frames still to drop at the start: the resampler's delay.
    skip: usize,
    total_in: u64,
    total_out: u64,
    from_rate: u64,
    to_rate: u64,
}

impl StreamResampler {
    pub fn new(from_rate: u32, to_rate: u32) -> Result<Self> {
        if from_rate == 0 || to_rate == 0 {
            return Err(Error::Audio(format!(
                "cannot resample from {from_rate} Hz to {to_rate} Hz"
            )));
        }
        let inner = if from_rate == to_rate {
            None
        } else {
            Some(
                Fft::<f32>::new(
                    from_rate as usize,
                    to_rate as usize,
                    STREAM_CHUNK,
                    1,
                    FixedSync::Input,
                )
                .map_err(|e| Error::Audio(format!("resampling: {e}")))?,
            )
        };
        Ok(Self {
            skip: inner.as_ref().map_or(0, |r| r.output_delay()),
            inner,
            pending: Vec::new(),
            total_in: 0,
            total_out: 0,
            from_rate: u64::from(from_rate),
            to_rate: u64::from(to_rate),
        })
    }

    /// Resamples `input`, appending the output that is ready to `out`.
    pub fn push(&mut self, input: &[f32], out: &mut Vec<f32>) -> Result<()> {
        self.total_in += input.len() as u64;
        if self.inner.is_none() {
            out.extend_from_slice(input);
            self.total_out += input.len() as u64;
            return Ok(());
        }
        self.pending.extend_from_slice(input);
        let mut start = 0;
        while let Some(need) = self.inner.as_ref().map(|r| r.input_frames_next())
            && self.pending.len() - start >= need
        {
            self.process(start, need, out, u64::MAX)?;
            start += need;
        }
        self.pending.drain(..start);
        Ok(())
    }

    /// Flushes the input still held back, padding the last chunk with silence, and appends
    /// the remaining output to `out`. The resampler is spent afterwards.
    pub fn finish(&mut self, out: &mut Vec<f32>) -> Result<()> {
        let expected = (self.total_in * self.to_rate).div_ceil(self.from_rate);
        while self.total_out < expected {
            let Some(need) = self.inner.as_ref().map(|r| r.input_frames_next()) else {
                break;
            };
            if self.pending.len() < need {
                self.pending.resize(need, 0.0);
            }
            self.process(0, need, out, expected)?;
            self.pending.drain(..need);
        }
        self.pending.clear();
        Ok(())
    }

    /// Runs one chunk of `pending[start..start + len]`, dropping the start-up delay and
    /// stopping the total output at `limit`.
    fn process(&mut self, start: usize, len: usize, out: &mut Vec<f32>, limit: u64) -> Result<()> {
        let audio_err = |e: &dyn std::fmt::Display| Error::Audio(format!("resampling: {e}"));
        let Some(resampler) = &mut self.inner else {
            return Ok(());
        };
        let input = InterleavedSlice::new(&self.pending[start..start + len], 1, len)
            .map_err(|e| audio_err(&e))?;
        let output = resampler
            .process(&input, None)
            .map_err(|e| audio_err(&e))?
            .take_data();
        let dropped = self.skip.min(output.len());
        self.skip -= dropped;
        let room = usize::try_from(limit - self.total_out).unwrap_or(usize::MAX);
        let ready = &output[dropped..];
        let ready = &ready[..ready.len().min(room)];
        out.extend_from_slice(ready);
        self.total_out += ready.len() as u64;
        Ok(())
    }
}

/// Window used for level measurements: 20 ms at 16 kHz.
const LEVEL_WINDOW: usize = 320;

/// RMS level of the loudest 20 ms window, in `[0, 1]` for samples in `[-1, 1]`.
///
/// Normal speech on the user's headset measured 0.023 (-33 dBFS); a quiet room is around
/// 0.001–0.002.
pub fn peak_window_rms(samples: &[f32]) -> f32 {
    samples
        .chunks(LEVEL_WINDOW)
        .map(|w| (w.iter().map(|s| s * s).sum::<f32>() / w.len() as f32).sqrt())
        .fold(0.0, f32::max)
}

/// Loudest-window RMS below which a clip counts as silence and is not sent to Whisper, when the
/// voice-activity model checks what passes (about -54 dBFS). Whisper tends to invent text
/// ("Thank you.") for silent clips. The voice-activity model rejects noise, so this gate only
/// has to keep out near-silence and can let quiet speakers through.
pub const SILENCE_RMS: f32 = 0.002;

/// The gate used when the voice-activity model is missing (about -46 dBFS): with nothing else
/// to reject room noise, the level check stays strict.
pub const SILENCE_RMS_WITHOUT_VAD: f32 = 0.005;

/// `true` when no 20 ms window of the clip is louder than `gate` ([`SILENCE_RMS`] or
/// [`SILENCE_RMS_WITHOUT_VAD`]).
pub fn is_silent(samples: &[f32], gate: f32) -> bool {
    peak_window_rms(samples) < gate
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;

    fn sine(freq: f32, rate: u32, seconds: f32, amplitude: f32) -> Vec<f32> {
        let n = (rate as f32 * seconds) as usize;
        (0..n)
            .map(|i| amplitude * (TAU * freq * i as f32 / rate as f32).sin())
            .collect()
    }

    fn rms(samples: &[f32]) -> f32 {
        (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
    }

    /// Upward zero crossings per second, a cheap frequency estimate.
    fn frequency(samples: &[f32], rate: u32) -> f32 {
        let ups = samples
            .windows(2)
            .filter(|w| w[0] < 0.0 && w[1] >= 0.0)
            .count();
        ups as f32 * rate as f32 / samples.len() as f32
    }

    #[test]
    fn stereo_downmix_averages_channels() {
        let mut out = Vec::new();
        // Frames: (1, -1) cancels, (0.5, 0.5) stays, (1, 0) halves.
        push_mono(&mut out, &[1.0f32, -1.0, 0.5, 0.5, 1.0, 0.0], 2, usize::MAX);
        assert_eq!(out, vec![0.0, 0.5, 0.5]);
    }

    #[test]
    fn mono_passes_through() {
        let mut out = vec![0.25];
        push_mono(&mut out, &[0.1f32, -0.2, 0.3], 1, usize::MAX);
        assert_eq!(out, vec![0.25, 0.1, -0.2, 0.3]);
    }

    #[test]
    fn six_channels_and_partial_frame() {
        let mut out = Vec::new();
        let mut frames = vec![0.6f32; 6];
        frames.extend([0.6, 0.6]); // incomplete second frame is ignored
        push_mono(&mut out, &frames, 6, usize::MAX);
        assert_eq!(out.len(), 1);
        assert!((out[0] - 0.6).abs() < 1e-6);
    }

    #[test]
    fn integer_samples_scale_to_unit_range() {
        let mut out = Vec::new();
        push_mono(&mut out, &[i16::MAX, i16::MIN, 0], 1, usize::MAX);
        assert!((out[0] - 1.0).abs() < 1e-3, "{out:?}");
        assert!((out[1] + 1.0).abs() < 1e-6, "{out:?}");
        assert_eq!(out[2], 0.0);

        let mut out = Vec::new();
        // u16 is offset binary: 32768 is silence.
        push_mono(&mut out, &[32768u16, u16::MAX, 0], 1, usize::MAX);
        assert_eq!(out[0], 0.0);
        assert!(out[1] > 0.99 && out[2] < -0.99, "{out:?}");
    }

    #[test]
    fn wide_and_24_bit_samples_scale_to_unit_range() {
        fn check<T: Sample>(min: T, mid: T, max: T)
        where
            f32: FromSample<T>,
        {
            let mut out = Vec::new();
            push_mono(&mut out, &[min, mid, max], 1, usize::MAX);
            assert!((out[0] + 1.0).abs() < 1e-3, "{out:?}");
            assert!(out[1].abs() < 1e-3, "{out:?}");
            assert!((out[2] - 1.0).abs() < 1e-3, "{out:?}");
        }
        let i24 = |v| cpal::I24::new(v).unwrap();
        let u24 = |v| cpal::U24::new(v).unwrap();
        check(i24(-(1 << 23)), i24(0), i24((1 << 23) - 1));
        check(u24(0), u24(1 << 23), u24((1 << 24) - 1));
        check(i64::MIN, 0, i64::MAX);
        check(0u32, 1u32 << 31, u32::MAX);
        check(0u64, 1u64 << 63, u64::MAX);
    }

    #[test]
    fn stops_at_max_len() {
        let mut out = vec![0.0; 3];
        push_mono(&mut out, &[1.0f32; 20], 2, 5);
        assert_eq!(out.len(), 5);
        push_mono(&mut out, &[1.0f32; 20], 2, 5);
        assert_eq!(out.len(), 5);
    }

    #[test]
    fn resample_48k_keeps_length_pitch_and_level() {
        let input = sine(440.0, 48_000, 1.0, 0.5);
        let out = resample(input, 48_000, 16_000).unwrap();
        assert!((out.len() as i64 - 16_000).abs() <= 2, "len {}", out.len());
        // Skip the edges, where the filter rings.
        let middle = &out[800..15_200];
        assert!((frequency(middle, 16_000) - 440.0).abs() < 3.0);
        assert!(
            (rms(middle) - 0.5 / 2f32.sqrt()).abs() < 0.01,
            "rms {}",
            rms(middle)
        );
    }

    #[test]
    fn resample_44k1_keeps_length_pitch_and_level() {
        let input = sine(1_000.0, 44_100, 2.0, 0.8);
        let out = resample(input, 44_100, 16_000).unwrap();
        assert!((out.len() as i64 - 32_000).abs() <= 2, "len {}", out.len());
        let middle = &out[1_600..30_400];
        assert!((frequency(middle, 16_000) - 1_000.0).abs() < 5.0);
        assert!((rms(middle) - 0.8 / 2f32.sqrt()).abs() < 0.01);
    }

    #[test]
    fn resample_removes_tones_above_8khz() {
        // 12 kHz cannot exist at 16 kHz; without filtering it would fold down to 4 kHz.
        let input = sine(12_000.0, 48_000, 1.0, 0.5);
        let out = resample(input, 48_000, 16_000).unwrap();
        assert!(rms(&out[800..15_200]) < 0.01, "rms {}", rms(&out));
    }

    /// Feeds `input` to a [`StreamResampler`] in uneven pieces, as a network stream would.
    fn stream_resample(input: &[f32], from: u32, to: u32) -> Vec<f32> {
        let mut r = StreamResampler::new(from, to).unwrap();
        let mut out = Vec::new();
        let mut rest = input;
        let sizes = [1, 7, 333, 480, 1201, 4096, 2];
        for &n in sizes.iter().cycle() {
            if rest.is_empty() {
                break;
            }
            let (piece, tail) = rest.split_at(n.min(rest.len()));
            r.push(piece, &mut out).unwrap();
            rest = tail;
        }
        r.finish(&mut out).unwrap();
        out
    }

    #[test]
    fn streamed_24k_to_48k_keeps_length_pitch_and_level() {
        let input = sine(440.0, 24_000, 1.0, 0.5);
        let out = stream_resample(&input, 24_000, 48_000);
        assert_eq!(out.len(), 48_000);
        let middle = &out[2_400..45_600];
        assert!((frequency(middle, 48_000) - 440.0).abs() < 3.0);
        assert!((rms(middle) - 0.5 / 2f32.sqrt()).abs() < 0.01);
        // Lines up with the input: the tone starts at the start, not after the filter delay.
        assert!(out[..200].iter().any(|s| s.abs() > 0.1));
        // Matches the whole-clip resampler.
        let whole = resample(input, 24_000, 48_000).unwrap();
        let diff = rms(&out[2_400..45_600]
            .iter()
            .zip(&whole[2_400..45_600])
            .map(|(a, b)| a - b)
            .collect::<Vec<_>>());
        assert!(diff < 0.01, "differs from resample() by {diff}");
    }

    #[test]
    fn streamed_24k_to_44k1_keeps_length_and_pitch() {
        let input = sine(1_000.0, 24_000, 0.5, 0.8);
        let out = stream_resample(&input, 24_000, 44_100);
        assert_eq!(out.len(), 22_050);
        let middle = &out[2_205..19_845];
        assert!((frequency(middle, 44_100) - 1_000.0).abs() < 5.0);
        assert!((rms(middle) - 0.8 / 2f32.sqrt()).abs() < 0.01);
    }

    #[test]
    fn streamed_output_starts_before_the_end() {
        // Speech must start playing while the rest is still downloading.
        let mut r = StreamResampler::new(24_000, 48_000).unwrap();
        let mut out = Vec::new();
        r.push(&sine(440.0, 24_000, 0.05, 0.5), &mut out).unwrap();
        assert!(out.len() >= 1_000, "only {} samples after 50 ms", out.len());
    }

    #[test]
    fn streamed_same_rate_short_and_bad_rates() {
        let mut r = StreamResampler::new(24_000, 24_000).unwrap();
        let mut out = Vec::new();
        r.push(&[0.1, 0.2], &mut out).unwrap();
        r.finish(&mut out).unwrap();
        assert_eq!(out, vec![0.1, 0.2]);
        // Shorter than one chunk: everything comes out of `finish`.
        assert_eq!(stream_resample(&[0.3; 100], 24_000, 48_000).len(), 200);
        assert!(stream_resample(&[], 24_000, 48_000).is_empty());
        assert!(StreamResampler::new(0, 48_000).is_err());
    }

    #[test]
    fn resample_same_rate_and_empty() {
        let input = vec![0.1, 0.2, 0.3];
        assert_eq!(resample(input.clone(), 16_000, 16_000).unwrap(), input);
        assert!(resample(Vec::new(), 48_000, 16_000).unwrap().is_empty());
        assert!(resample(vec![0.0; 10], 0, 16_000).is_err());
    }

    #[test]
    fn silence_gate() {
        for gate in [SILENCE_RMS, SILENCE_RMS_WITHOUT_VAD] {
            assert!(is_silent(&[], gate));
            assert!(is_silent(&vec![0.0; 16_000], gate));
            // Faint hiss around -56 dBFS is silence.
            let hiss: Vec<f32> = (0..16_000)
                .map(|i| if i % 2 == 0 { 0.0016 } else { -0.0016 })
                .collect();
            assert!(is_silent(&hiss, gate));
            // One short loud word in a second of quiet is not.
            let mut speech = vec![0.0; 16_000];
            speech[8_000..8_800].copy_from_slice(&sine(200.0, 16_000, 0.05, 0.1));
            assert!(!is_silent(&speech, gate));
        }
        // A quiet word at -50 dBFS passes the gate used with the voice-activity model, not the
        // strict one.
        let mut quiet = vec![0.0; 16_000];
        quiet[8_000..8_800].copy_from_slice(&sine(200.0, 16_000, 0.05, 0.0045));
        assert!(!is_silent(&quiet, SILENCE_RMS));
        assert!(is_silent(&quiet, SILENCE_RMS_WITHOUT_VAD));
        // The gates sit where the settings say: about -54 and -46 dBFS.
        assert!((20.0 * SILENCE_RMS.log10() + 54.0).abs() < 0.5);
        assert!((20.0 * SILENCE_RMS_WITHOUT_VAD.log10() + 46.0).abs() < 0.5);
    }
}
