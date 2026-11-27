//! Sample-rate conversion (mono) built on rubato's FFT resampler.

use rubato::audioadapter_buffers::direct::SequentialSlice;
use rubato::{Fft, FixedSync, Resampler};

use crate::error::AudioError;

const CHUNK: usize = 1024;

fn err(e: impl std::fmt::Display) -> AudioError {
    AudioError::Resample(e.to_string())
}

/// Resample a whole in-memory mono clip from `from` Hz to `to` Hz.
pub fn resample_mono(input: &[f32], from: u32, to: u32) -> Result<Vec<f32>, AudioError> {
    if from == to || input.is_empty() {
        return Ok(input.to_vec());
    }
    let mut rs =
        Fft::<f32>::new(from as usize, to as usize, CHUNK, 1, FixedSync::Both).map_err(err)?;
    let adapter = SequentialSlice::new(input, 1, input.len()).map_err(err)?;
    let out = rs.process_all(&adapter, input.len(), None).map_err(err)?;
    Ok(out.take_data())
}

/// Streaming mono resampler: `push` arbitrary-length blocks, then `finish` to flush the tail.
///
/// The filter's start-up delay is removed and the total output length matches
/// `round(input_len * to / from)`.
pub struct StreamResampler {
    inner: Option<Fft<f32>>,
    pending: Vec<f32>,
    delay_left: usize,
    total_in: u64,
    total_out: u64,
    ratio: f64,
}

impl StreamResampler {
    /// Create a resampler from `from` Hz to `to` Hz. Equal rates make it a pass-through.
    pub fn new(from: u32, to: u32) -> Result<Self, AudioError> {
        let (inner, delay_left) = if from == to {
            (None, 0)
        } else {
            let rs = Fft::<f32>::new(from as usize, to as usize, CHUNK, 1, FixedSync::Input)
                .map_err(err)?;
            let delay = rs.output_delay();
            (Some(rs), delay)
        };
        Ok(Self {
            inner,
            pending: Vec::new(),
            delay_left,
            total_in: 0,
            total_out: 0,
            ratio: f64::from(to) / f64::from(from),
        })
    }

    /// Feed input samples; returns the output produced so far.
    pub fn push(&mut self, input: &[f32]) -> Result<Vec<f32>, AudioError> {
        self.total_in += input.len() as u64;
        let Some(rs) = self.inner.as_mut() else {
            self.total_out += input.len() as u64;
            return Ok(input.to_vec());
        };
        self.pending.extend_from_slice(input);
        let mut out = Vec::new();
        loop {
            let need = rs.input_frames_next();
            if self.pending.len() < need {
                break;
            }
            let adapter = SequentialSlice::new(&self.pending[..need], 1, need).map_err(err)?;
            let o = rs.process(&adapter, None).map_err(err)?.take_data();
            self.pending.drain(..need);
            Self::absorb(&mut self.delay_left, &mut out, o);
        }
        self.total_out += out.len() as u64;
        Ok(out)
    }

    /// Flush the remaining samples (zero-padding the last partial chunk) and return them.
    pub fn finish(&mut self) -> Result<Vec<f32>, AudioError> {
        let Some(rs) = self.inner.as_mut() else {
            return Ok(Vec::new());
        };
        let expected = (self.total_in as f64 * self.ratio).round() as u64;
        let mut out = Vec::new();
        // Bounded: the pending tail plus the filter delay is at most a few chunks.
        for _ in 0..16 {
            if self.total_out + out.len() as u64 >= expected {
                break;
            }
            let need = rs.input_frames_next();
            self.pending.resize(need, 0.0);
            let adapter = SequentialSlice::new(&self.pending[..need], 1, need).map_err(err)?;
            let o = rs.process(&adapter, None).map_err(err)?.take_data();
            self.pending.clear();
            Self::absorb(&mut self.delay_left, &mut out, o);
        }
        let room = expected.saturating_sub(self.total_out) as usize;
        out.truncate(room);
        self.total_out += out.len() as u64;
        Ok(out)
    }

    fn absorb(delay_left: &mut usize, out: &mut Vec<f32>, mut chunk: Vec<f32>) {
        let skip = (*delay_left).min(chunk.len());
        *delay_left -= skip;
        chunk.drain(..skip);
        out.extend(chunk);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f32, rate: u32, secs: f32) -> Vec<f32> {
        let n = (rate as f32 * secs) as usize;
        (0..n)
            .map(|i| (2.0 * std::f32::consts::PI * freq * i as f32 / rate as f32).sin() * 0.5)
            .collect()
    }

    /// Estimate frequency from rising zero crossings, ignoring the edges.
    fn freq_estimate(x: &[f32], rate: u32) -> f32 {
        let body = &x[x.len() / 10..x.len() - x.len() / 10];
        let crossings = body
            .windows(2)
            .filter(|w| w[0] <= 0.0 && w[1] > 0.0)
            .count();
        crossings as f32 * rate as f32 / body.len() as f32
    }

    #[test]
    fn clip_length_and_frequency() {
        let input = sine(440.0, 48_000, 2.0);
        let out = resample_mono(&input, 48_000, 16_000).unwrap();
        assert!((out.len() as i64 - 32_000).abs() <= 8, "len {}", out.len());
        let f = freq_estimate(&out, 16_000);
        assert!((f - 440.0).abs() < 8.0, "freq {f}");
    }

    #[test]
    fn streaming_matches_expected_length_and_frequency() {
        let input = sine(300.0, 44_100, 1.5);
        let mut rs = StreamResampler::new(44_100, 16_000).unwrap();
        let mut out = Vec::new();
        for block in input.chunks(333) {
            out.extend(rs.push(block).unwrap());
        }
        out.extend(rs.finish().unwrap());
        let expected = (input.len() as f64 * 16_000.0 / 44_100.0).round() as usize;
        assert_eq!(out.len(), expected);
        let f = freq_estimate(&out, 16_000);
        assert!((f - 300.0).abs() < 8.0, "freq {f}");
    }

    #[test]
    fn passthrough_when_rates_match() {
        let input = sine(100.0, 16_000, 0.1);
        let mut rs = StreamResampler::new(16_000, 16_000).unwrap();
        assert_eq!(rs.push(&input).unwrap(), input);
        assert!(rs.finish().unwrap().is_empty());
        assert_eq!(resample_mono(&input, 16_000, 16_000).unwrap(), input);
    }

    #[test]
    fn empty_input_is_fine() {
        let mut rs = StreamResampler::new(48_000, 16_000).unwrap();
        assert!(rs.finish().unwrap().is_empty());
        assert!(resample_mono(&[], 48_000, 16_000).unwrap().is_empty());
    }
}
