//! Short synthesized earcons (no asset files).

use std::f32::consts::TAU;

/// Sample rate cues are synthesized at (rodio resamples to the device rate).
const CUE_RATE: u32 = 44_100;

/// A short audible cue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Cue {
    /// Two soft rising blips: the microphone is live.
    ListenStart,
    /// Two soft falling blips: listening ended.
    ListenStop,
    /// A low double buzz: something went wrong.
    Error,
    /// A short single low blip: the action was cancelled.
    Cancelled,
    /// One very soft tick: Emily is still working, the answer is not here yet.
    Thinking,
    /// Two tiny rising blips: the last turn was taken back and Emily is still listening.
    StillListening,
}

/// Synthesize `cue` as mono `f32` samples; returns `(samples, sample_rate)`.
pub fn synthesize_cue(cue: Cue) -> (Vec<f32>, u32) {
    let mut out = Vec::new();
    match cue {
        Cue::ListenStart => {
            blip(&mut out, 660.0, 55, 0.18);
            silence(&mut out, 10);
            blip(&mut out, 880.0, 55, 0.18);
        }
        Cue::ListenStop => {
            blip(&mut out, 880.0, 55, 0.16);
            silence(&mut out, 10);
            blip(&mut out, 620.0, 55, 0.16);
        }
        Cue::Error => {
            buzz(&mut out, 130.0, 90, 0.22);
            silence(&mut out, 60);
            buzz(&mut out, 130.0, 90, 0.22);
        }
        Cue::Cancelled => blip(&mut out, 330.0, 70, 0.16),
        Cue::Thinking => blip(&mut out, 520.0, 40, 0.07),
        Cue::StillListening => {
            blip(&mut out, 740.0, 35, 0.10);
            silence(&mut out, 8);
            blip(&mut out, 990.0, 35, 0.10);
        }
    }
    (out, CUE_RATE)
}

fn frames(ms: u32) -> usize {
    (CUE_RATE as usize * ms as usize) / 1000
}

fn silence(out: &mut Vec<f32>, ms: u32) {
    out.resize(out.len() + frames(ms), 0.0);
}

/// Gentle envelope: raised-cosine attack over the first 15 % and decay over the rest.
fn envelope(i: usize, n: usize) -> f32 {
    let t = i as f32 / n as f32;
    let attack = 0.15;
    if t < attack {
        0.5 - 0.5 * (std::f32::consts::PI * t / attack).cos()
    } else {
        let d = (t - attack) / (1.0 - attack);
        0.5 + 0.5 * (std::f32::consts::PI * d).cos()
    }
}

fn blip(out: &mut Vec<f32>, freq: f32, ms: u32, volume: f32) {
    let n = frames(ms);
    out.extend((0..n).map(|i| {
        let phase = TAU * freq * i as f32 / CUE_RATE as f32;
        phase.sin() * envelope(i, n) * volume
    }));
}

/// A low tone with a couple of harmonics for a buzzy character.
fn buzz(out: &mut Vec<f32>, freq: f32, ms: u32, volume: f32) {
    let n = frames(ms);
    out.extend((0..n).map(|i| {
        let p = TAU * freq * i as f32 / CUE_RATE as f32;
        let s = (p.sin() + 0.5 * (2.0 * p).sin() + 0.25 * (3.0 * p).sin()) / 1.75;
        s * envelope(i, n) * volume
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Cue; 6] = [
        Cue::ListenStart,
        Cue::ListenStop,
        Cue::Error,
        Cue::Cancelled,
        Cue::Thinking,
        Cue::StillListening,
    ];

    #[test]
    fn cues_are_non_empty_and_bounded() {
        for cue in ALL {
            let (s, rate) = synthesize_cue(cue);
            assert!(!s.is_empty(), "{cue:?}");
            assert_eq!(rate, CUE_RATE);
            assert!(s.iter().all(|v| (-1.0..=1.0).contains(v)), "{cue:?}");
            assert!(s.iter().any(|v| v.abs() > 0.01), "{cue:?} is silent");
        }
    }

    #[test]
    fn durations_are_short() {
        let (s, rate) = synthesize_cue(Cue::ListenStart);
        let ms = s.len() as u32 * 1000 / rate;
        assert!((100..=140).contains(&ms), "{ms}");
        let (s, rate) = synthesize_cue(Cue::Cancelled);
        assert!(s.len() as u32 * 1000 / rate < 100);
        // The new cues are shorter and quieter than the others: they must not startle.
        for cue in [Cue::Thinking, Cue::StillListening] {
            let (s, rate) = synthesize_cue(cue);
            assert!(s.len() as u32 * 1000 / rate <= 90, "{cue:?}");
            assert!(s.iter().all(|v| v.abs() <= 0.11), "{cue:?} is too loud");
        }
    }

    #[test]
    fn starts_and_ends_near_zero() {
        for cue in ALL {
            let (s, _) = synthesize_cue(cue);
            assert!(s[0].abs() < 1e-3 && s[s.len() - 1].abs() < 1e-2, "{cue:?}");
        }
    }
}
