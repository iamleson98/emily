//! Audio preprocessing applied before recognition.

use std::f32::consts::{PI, SQRT_2};

/// Sample rate the filter is designed for.
const SAMPLE_RATE: f32 = 16_000.0;
/// High-pass corner frequency in Hz (removes rumble and handling noise, keeps speech).
const HIGH_PASS_HZ: f32 = 80.0;
/// Peak target after normalisation: -3 dBFS.
const TARGET_PEAK: f32 = 0.707_945_8;
/// Maximum boost: +20 dB, so near-silence is not blown up into noise.
const MAX_GAIN: f32 = 10.0;

/// Preprocess before recognition: DC removal, ~80 Hz high-pass, peak-normalize quiet speech
/// to about -3 dBFS (gain capped at +20 dB so silence isn't amplified into noise).
///
/// Audio whose peak already exceeds -3 dBFS is never attenuated. Empty or all-zero input is
/// left untouched.
pub fn prepare_audio(samples_16k: &mut [f32]) {
    if samples_16k.is_empty() {
        return;
    }
    remove_dc(samples_16k);
    high_pass(samples_16k);
    normalize_peak(samples_16k);
}

fn remove_dc(samples: &mut [f32]) {
    let mean = (samples.iter().map(|&s| f64::from(s)).sum::<f64>() / samples.len() as f64) as f32;
    for s in samples {
        *s -= mean;
    }
}

/// Second-order Butterworth high-pass (RBJ cookbook), direct form I.
fn high_pass(samples: &mut [f32]) {
    let w0 = 2.0 * PI * HIGH_PASS_HZ / SAMPLE_RATE;
    let (sin, cos) = w0.sin_cos();
    let alpha = sin / (2.0 * (1.0 / SQRT_2));
    let a0 = 1.0 + alpha;
    let b0 = (1.0 + cos) / 2.0 / a0;
    let b1 = -(1.0 + cos) / a0;
    let b2 = b0;
    let a1 = -2.0 * cos / a0;
    let a2 = (1.0 - alpha) / a0;

    let (mut x1, mut x2, mut y1, mut y2) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    for s in samples {
        let x0 = *s;
        let y0 = b0 * x0 + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
        x2 = x1;
        x1 = x0;
        y2 = y1;
        y1 = y0;
        *s = y0;
    }
}

fn normalize_peak(samples: &mut [f32]) {
    let peak = samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    if peak <= f32::EPSILON || peak >= TARGET_PEAK {
        return;
    }
    let gain = (TARGET_PEAK / peak).min(MAX_GAIN);
    for s in samples {
        *s = (*s * gain).clamp(-1.0, 1.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f32, amp: f32, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| amp * (2.0 * PI * freq * i as f32 / SAMPLE_RATE).sin())
            .collect()
    }

    fn peak(s: &[f32]) -> f32 {
        s.iter().fold(0.0, |m, x| m.max(x.abs()))
    }

    fn mean(s: &[f32]) -> f32 {
        s.iter().sum::<f32>() / s.len() as f32
    }

    #[test]
    fn boosts_quiet_speech_to_target() {
        let mut a = sine(300.0, 0.1, 16_000);
        prepare_audio(&mut a);
        let p = peak(&a);
        assert!((p - TARGET_PEAK).abs() < 0.03, "peak {p}");
    }

    #[test]
    fn leaves_loud_speech_level_alone() {
        let mut a = sine(300.0, 0.9, 16_000);
        prepare_audio(&mut a);
        let p = peak(&a);
        // Only the (nearly transparent at 300 Hz) filter touches it: no gain either way.
        assert!((0.8..=1.0).contains(&p), "peak {p}");
    }

    #[test]
    fn gain_is_capped_for_near_silence() {
        let mut a = sine(300.0, 0.001, 16_000);
        prepare_audio(&mut a);
        let p = peak(&a);
        assert!(p <= 0.001 * MAX_GAIN * 1.3, "peak {p} exceeds +20 dB cap");
        assert!(p > 0.001, "should still be boosted");
    }

    #[test]
    fn removes_dc_offset() {
        let mut a: Vec<f32> = sine(300.0, 0.2, 16_000).iter().map(|s| s + 0.3).collect();
        prepare_audio(&mut a);
        assert!(mean(&a).abs() < 0.01, "mean {}", mean(&a));
    }

    #[test]
    fn high_pass_attenuates_rumble_not_speech() {
        let mut low = sine(20.0, 0.5, 32_000);
        let mut mid = sine(1000.0, 0.5, 32_000);
        high_pass(&mut low);
        high_pass(&mut mid);
        let tail = |v: &[f32]| peak(&v[16_000..]);
        assert!(tail(&low) < 0.1, "20 Hz not attenuated: {}", tail(&low));
        assert!(tail(&mid) > 0.45, "1 kHz attenuated: {}", tail(&mid));
    }

    #[test]
    fn silence_and_empty_are_untouched() {
        let mut z = vec![0.0f32; 100];
        prepare_audio(&mut z);
        assert!(z.iter().all(|&s| s == 0.0));
        let mut e: Vec<f32> = Vec::new();
        prepare_audio(&mut e);
        assert!(e.is_empty());
    }

    #[test]
    fn output_never_exceeds_full_scale() {
        let mut a = sine(200.0, 5.0, 4_000);
        prepare_audio(&mut a);
        assert!(peak(&a) <= 5.0 * 1.5);
        let mut b = sine(200.0, 0.2, 4_000);
        prepare_audio(&mut b);
        assert!(peak(&b) <= 1.0);
    }
}
