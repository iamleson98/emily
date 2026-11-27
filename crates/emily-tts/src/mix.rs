//! Joining speech from several voices: resampling to one rate and inserting pauses.

use crate::Speech;

/// Silence between spans spoken by different voices.
pub(crate) const SPAN_GAP_MS: u32 = 40;
/// Lobes of the windowed sinc on each side (at the lower of the two rates).
const SINC_LOBES: f64 = 12.0;

/// Resample mono audio from `from` Hz to `to` Hz with a Hann-windowed sinc (band-limited, so
/// downsampling does not alias). Returns the input unchanged when the rates are equal.
pub(crate) fn resample(samples: &[f32], from: u32, to: u32) -> Vec<f32> {
    if from == to || samples.is_empty() || from == 0 || to == 0 {
        return samples.to_vec();
    }
    let step = f64::from(from) / f64::from(to); // input samples per output sample
    let cutoff = (1.0 / step).min(1.0); // low-pass at the smaller Nyquist
    let half = (SINC_LOBES / cutoff).ceil();
    let out_len = ((samples.len() as f64) / step).round() as usize;
    let last = samples.len() as isize - 1;
    (0..out_len)
        .map(|i| {
            let t = i as f64 * step;
            let lo = (t - half).ceil() as isize;
            let hi = (t + half).floor() as isize;
            let mut acc = 0.0f64;
            let mut norm = 0.0f64;
            for k in lo.max(0)..=hi.min(last) {
                let x = k as f64 - t;
                let arg = std::f64::consts::PI * x * cutoff;
                let sinc = if arg.abs() < 1e-9 {
                    1.0
                } else {
                    arg.sin() / arg
                };
                let window = 0.5 * (1.0 + (std::f64::consts::PI * x / half).cos());
                let w = sinc * window * cutoff;
                acc += w * f64::from(samples[k as usize]);
                norm += w;
            }
            // Normalise so a constant signal stays constant, including at the edges.
            if norm.abs() > 1e-6 {
                (acc / norm) as f32
            } else {
                0.0
            }
        })
        .collect()
}

/// Concatenate `parts` at the sample rate of the first non-empty part, with
/// [`SPAN_GAP_MS`] of silence between them. Empty parts are skipped.
pub(crate) fn concat(parts: Vec<Speech>) -> Speech {
    let mut parts = parts.into_iter().filter(|p| !p.samples.is_empty());
    let Some(first) = parts.next() else {
        return Speech {
            samples: Vec::new(),
            sample_rate: 24_000,
        };
    };
    let rate = first.sample_rate;
    let gap = (u64::from(rate) * u64::from(SPAN_GAP_MS) / 1000) as usize;
    let mut samples = first.samples;
    for part in parts {
        samples.resize(samples.len() + gap, 0.0);
        samples.extend(resample(&part.samples, part.sample_rate, rate));
    }
    Speech {
        samples,
        sample_rate: rate,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f32, rate: u32, secs: f32) -> Vec<f32> {
        (0..(rate as f32 * secs) as usize)
            .map(|i| 0.5 * (2.0 * std::f32::consts::PI * freq * i as f32 / rate as f32).sin())
            .collect()
    }

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt()
    }

    /// Frequency by counting rising zero crossings.
    fn freq(x: &[f32], rate: u32) -> f32 {
        let n = x.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
        n as f32 * rate as f32 / x.len() as f32
    }

    #[test]
    fn resampling_keeps_length_pitch_and_level() {
        for (from, to) in [(22_050, 24_000), (24_000, 22_050), (16_000, 24_000)] {
            let input = sine(440.0, from, 1.0);
            let out = resample(&input, from, to);
            assert!(
                (out.len() as i64 - i64::from(to)).abs() <= 1,
                "{}",
                out.len()
            );
            let mid = &out[out.len() / 10..out.len() * 9 / 10];
            assert!(
                (freq(mid, to) - 440.0).abs() < 6.0,
                "{from}->{to}: {}",
                freq(mid, to)
            );
            assert!((rms(mid) - rms(&input)).abs() < 0.01, "{from}->{to}");
        }
    }

    #[test]
    fn downsampling_removes_content_above_the_new_nyquist() {
        let input = sine(10_000.0, 24_000, 0.5);
        let out = resample(&input, 24_000, 16_000); // Nyquist 8 kHz
        assert!(rms(&out[200..out.len() - 200]) < 0.02);
    }

    #[test]
    fn same_rate_and_empty_are_untouched() {
        assert_eq!(resample(&[0.1, 0.2], 16_000, 16_000), vec![0.1, 0.2]);
        assert!(resample(&[], 16_000, 24_000).is_empty());
    }

    #[test]
    fn concat_joins_with_a_gap_at_the_first_rate() {
        let a = Speech {
            samples: vec![0.5; 2_400],
            sample_rate: 24_000,
        };
        let empty = Speech {
            samples: Vec::new(),
            sample_rate: 8_000,
        };
        let b = Speech {
            samples: vec![0.5; 2_205],
            sample_rate: 22_050,
        };
        let out = concat(vec![a, empty, b]);
        assert_eq!(out.sample_rate, 24_000);
        let gap = 24_000 * SPAN_GAP_MS as usize / 1000;
        assert_eq!(out.samples.len(), 2_400 + gap + 2_400);
        assert!(out.samples[2_400..2_400 + gap].iter().all(|s| *s == 0.0));
        assert!((out.samples[2_400 + gap + 1_000] - 0.5).abs() < 1e-3);
    }

    #[test]
    fn concat_of_nothing_is_empty() {
        assert!(concat(vec![]).samples.is_empty());
    }
}
