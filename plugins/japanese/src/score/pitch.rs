//! Pitch accent on a word: does the voice rise and fall where the word's accent says?
//!
//! A plain YIN tracker (de Cheveigné & Kawahara, 2002; ported from `tools/pronounce-ja/bench.py`)
//! gives the fundamental frequency every 10 ms. The word's expected high/low pattern comes from
//! VOICEVOX's accent (`reading::tones`). The verdict looks only at the **steps** where the
//! pattern changes (low to high after the first mora, high to low at the downstep), each in
//! semitones from the median pitch of the moras on both sides: a step that goes clearly the
//! wrong way is a fault. Correlating the whole contour was tried first and failed, because
//! natural downdrift makes flat words look falling. A step needs voiced frames on both sides,
//! so a word that ends in a devoiced mora (はし, かき) has no verdict, and neither has a
//! two-mora low-high word (a word said alone ends low).

/// Sample rate of the audio.
const SR: usize = 16_000;
/// Samples between two pitch frames (10 ms).
const HOP: usize = 160;
/// Samples in one analysis window (40 ms).
const WIN: usize = 640;
/// Lowest and highest pitch tracked, in Hz.
const F_RANGE: (f32, f32) = (70.0, 500.0);
/// YIN's threshold on the normalised difference.
const THRESH: f32 = 0.15;
/// Frames quieter than this (and than a tenth of the loudest frame) are silence.
const GATE: f32 = 0.004;
/// A side of a step needs this many voiced pitch frames (20 ms).
const MIN_VOICED: usize = 2;
/// Pitch frames are centred `WIN / 2` after their start; a CTC frame of 20 ms covers two
/// pitch frames. This shifts the mora's frames to line the two up (in pitch frames).
const SHIFT: isize = -2;

/// Pitch (Hz) per 10 ms frame; 0 = unvoiced or silent. Frame `k` is centred at
/// `k * 10 ms + 20 ms`.
pub fn track(audio: &[f32]) -> Vec<f32> {
    let tau_min = (SR as f32 / F_RANGE.1) as usize;
    let tau_max = (SR as f32 / F_RANGE.0) as usize;
    let last = audio.len().saturating_sub(WIN + tau_max);
    let starts: Vec<usize> = (0..=last).step_by(HOP).collect();
    if audio.len() < WIN + tau_max + 1 {
        return Vec::new();
    }
    let rms: Vec<f32> = starts
        .iter()
        .map(|&s| (energy(&audio[s..s + WIN]) / WIN as f32).sqrt())
        .collect();
    let gate = GATE.max(0.1 * rms.iter().copied().fold(0.0, f32::max));
    starts
        .iter()
        .zip(&rms)
        .map(|(&s, &r)| {
            if r < gate {
                return 0.0;
            }
            frame_f0(&audio[s..s + WIN + tau_max + 1], tau_min, tau_max)
        })
        .collect()
}

fn energy(x: &[f32]) -> f32 {
    x.iter().map(|v| v * v).sum()
}

/// Sum of squared differences between `a` and `b` (eight running sums, so it vectorises).
fn squared_difference(a: &[f32], b: &[f32]) -> f32 {
    let mut lanes = [0.0_f32; 8];
    let ((ca, ra), (cb, rb)) = (a.as_chunks::<8>(), b.as_chunks::<8>());
    for (xa, xb) in ca.iter().zip(cb) {
        for k in 0..8 {
            let d = xa[k] - xb[k];
            lanes[k] += d * d;
        }
    }
    let tail: f32 = ra.iter().zip(rb).map(|(x, y)| (x - y) * (x - y)).sum();
    lanes.iter().sum::<f32>() + tail
}

/// YIN on one frame `x` (`WIN + tau_max + 1` samples): the pitch in Hz, or 0.
fn frame_f0(x: &[f32], tau_min: usize, tau_max: usize) -> f32 {
    let head = &x[..WIN];
    let mut cmnd = vec![1.0_f32; tau_max + 3];
    let mut running = 0.0_f32;
    let mut best: Option<usize> = None;
    for tau in 1..=tau_max + 1 {
        let d = squared_difference(head, &x[tau..tau + WIN]);
        running += d;
        cmnd[tau] = if running > 1e-12 {
            d * tau as f32 / running
        } else {
            1.0
        };
        if tau < tau_min {
            continue;
        }
        match best {
            None if cmnd[tau] < THRESH => best = Some(tau),
            // Walk down to the bottom of the dip, then stop.
            Some(b) if cmnd[tau] < cmnd[b] => best = Some(b + 1),
            Some(_) => break,
            None => {}
        }
    }
    let Some(tau) = best else { return 0.0 };
    // Parabolic interpolation around the minimum.
    let (l, c, r) = (cmnd[tau - 1], cmnd[tau], cmnd[tau + 1]);
    let denom = l - 2.0 * c + r;
    let shift = if denom.abs() > 1e-9 {
        (0.5 * (l - r) / denom).clamp(-1.0, 1.0)
    } else {
        0.0
    };
    SR as f32 / (tau as f32 + shift)
}

/// What the learner's pitch did at each change of the expected pattern.
#[derive(Debug, Clone, PartialEq)]
pub struct Pitch {
    /// Expected tone of each mora (`true` = high).
    pub tones: Vec<bool>,
    /// For each step between two moras (`steps[i]` is mora `i` to mora `i + 1`): the pitch
    /// change in semitones (`None` = a side has no voiced frames).
    pub steps: Vec<Option<f32>>,
}

/// A step that went the wrong way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PitchFault {
    /// The mora before the step.
    pub from: usize,
    /// The mora after the step.
    pub to: usize,
    /// The step should have gone up (else down).
    pub rise: bool,
}

/// Measure the pitch of `audio` (16 kHz) on the moras whose 20 ms frame spans are `frames`.
/// `None` when no step between moras with different tones could be measured.
pub fn measure(audio: &[f32], frames: &[(usize, usize)], tones: &[bool]) -> Option<Pitch> {
    if frames.len() != tones.len() {
        return None;
    }
    let f0 = track(audio);
    // The model's last frame is a single spike: give the last mora as much room as a typical one.
    let mut frames = frames.to_vec();
    let mut lens: Vec<usize> = frames.iter().map(|s| s.1 - s.0).collect();
    lens.sort_unstable();
    let typical = lens.get(lens.len() / 2).copied().unwrap_or(0);
    if let Some(last) = frames.last_mut() {
        last.1 = last.1.max(last.0 + typical);
    }
    let steps: Vec<Option<f32>> = (1..frames.len())
        .map(|to| {
            let rise = tones[to];
            // A rise into the last mora is not judged: a word said alone ends low, so a
            // two-mora low-high word rarely rises (and VOICEVOX's own voice does not).
            if tones[to - 1] == rise || (rise && to + 1 == frames.len()) {
                return None;
            }
            step(&f0, frames[to - 1], frames[to], rise)
        })
        .collect();
    steps.iter().any(Option::is_some).then(|| Pitch {
        tones: tones.to_vec(),
        steps,
    })
}

/// Pitch frames of a mora's 20 ms span.
fn pitch_frames((a, b): (usize, usize), len: usize) -> (usize, usize) {
    let shift = |frame: usize| (frame as isize * 2 + SHIFT).clamp(0, len as isize) as usize;
    (shift(a), shift(b))
}

/// The median pitch (semitones) of the voiced frames of `f0`, if there are enough.
fn median_st(f0: &[f32]) -> Option<f32> {
    let mut voiced: Vec<f32> = f0.iter().copied().filter(|&f| f > 0.0).collect();
    if voiced.len() < MIN_VOICED {
        return None;
    }
    voiced.sort_by(f32::total_cmp);
    Some(12.0 * (voiced[voiced.len() / 2] / 100.0).log2())
}

/// The pitch change across a boundary where the tone changes, in semitones.
///
/// VOICEVOX and real voices both move the pitch *inside* the moras around a step (the peak sits
/// at the end of a high mora, the fall runs through the low one), so a drop compares the
/// second half of the high mora (the peak) with the second half of the low one (their whole
/// medians when a half has too few voiced frames). A rise compares the whole moras.
fn step(f0: &[f32], from: (usize, usize), to: (usize, usize), rise: bool) -> Option<f32> {
    let whole = |span| {
        let (a, b) = pitch_frames(span, f0.len());
        median_st(f0.get(a..b)?)
    };
    let late = |span| {
        let (a, b) = pitch_frames(span, f0.len());
        median_st(f0.get(a + (b - a.min(b)) / 2..b)?).or_else(|| whole(span))
    };
    if rise {
        Some(whole(to)? - whole(from)?)
    } else {
        Some(late(to)? - late(from)?)
    }
}

impl Pitch {
    /// The most wrong step, if one goes more than `limit` semitones the wrong way.
    pub fn fault(&self, limit: f64) -> Option<PitchFault> {
        let mut worst: Option<(f64, PitchFault)> = None;
        for (from, step) in self.steps.iter().enumerate() {
            let to = from + 1;
            let Some(step) = step else { continue };
            if self.tones[from] == self.tones[to] {
                continue;
            }
            let rise = self.tones[to];
            let wrong = if rise {
                -f64::from(*step)
            } else {
                f64::from(*step)
            };
            if wrong > limit && worst.is_none_or(|(w, _)| wrong > w) {
                worst = Some((wrong, PitchFault { from, to, rise }));
            }
        }
        worst.map(|(_, fault)| fault)
    }

    /// The measured steps with the expected direction positive, in semitones (for logs).
    pub fn right_way(&self) -> Vec<f64> {
        self.steps
            .iter()
            .enumerate()
            .filter_map(|(from, step)| {
                let step = f64::from((*step)?);
                Some(if self.tones[from + 1] { step } else { -step })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(f: impl Fn(f32) -> f32, hz: f32, seconds: f32) -> Vec<f32> {
        (0..(SR as f32 * seconds) as usize)
            .map(|i| 0.3 * f(hz * i as f32 / SR as f32))
            .collect()
    }

    fn sine(x: f32) -> f32 {
        (std::f32::consts::TAU * x).sin()
    }

    fn saw(x: f32) -> f32 {
        2.0 * (x - x.floor()) - 1.0
    }

    fn median_hz(f0: &[f32]) -> f32 {
        let mut v: Vec<f32> = f0.iter().copied().filter(|&f| f > 0.0).collect();
        v.sort_by(f32::total_cmp);
        v[v.len() / 2]
    }

    #[test]
    fn a_steady_tone_is_tracked_within_two_percent() {
        for hz in [110.0_f32, 180.0, 250.0, 330.0] {
            for wave in [sine as fn(f32) -> f32, saw] {
                let f0 = track(&tone(wave, hz, 0.6));
                let got = median_hz(&f0);
                assert!((got - hz).abs() / hz < 0.02, "{hz}: {got}");
            }
        }
    }

    #[test]
    fn silence_and_noise_have_no_pitch() {
        assert!(track(&vec![0.0; 8_000]).iter().all(|&f| f == 0.0));
        assert!(track(&[0.0; 100]).is_empty());
        let mut seed = 12_345_u32;
        let noise: Vec<f32> = (0..8_000)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 8) as f32 / 8_388_608.0 - 1.0
            })
            .collect();
        let voiced = track(&noise).iter().filter(|&&f| f > 0.0).count();
        assert!(voiced < 5, "{voiced} voiced frames in noise");
    }

    /// Three moras of 0.2 s each at `a`, `b` and `c` Hz, then silence.
    fn three_moras(a: f32, b: f32, c: f32) -> (Vec<f32>, Vec<(usize, usize)>) {
        let mut audio = Vec::new();
        for hz in [a, b, c] {
            audio.extend(tone(sine, hz, 0.2));
        }
        audio.extend(vec![0.0; 4_000]);
        (audio, vec![(0, 10), (10, 20), (20, 30)])
    }

    #[test]
    fn a_rise_and_a_drop_are_measured_in_semitones() {
        let (audio, frames) = three_moras(150.0, 200.0, 200.0);
        let rise = measure(&audio, &frames, &[false, true, true]).unwrap();
        let step = rise.right_way()[0];
        assert!((step - 4.98).abs() < 0.5, "{step}");
        assert_eq!(rise.fault(1.0), None);
        // The same rise heard against a word that should fall.
        let wrong = measure(&audio, &frames, &[true, false, false]).unwrap();
        assert_eq!(
            wrong.fault(1.0),
            Some(PitchFault {
                from: 0,
                to: 1,
                rise: false
            })
        );
        assert!(wrong.fault(6.0).is_none(), "a limit above the step");
        let (audio, frames) = three_moras(200.0, 150.0, 150.0);
        let drop = measure(&audio, &frames, &[true, false, false]).unwrap();
        assert_eq!(drop.fault(1.0), None);
        let wrong = measure(&audio, &frames, &[false, true, true]).unwrap();
        assert_eq!(wrong.fault(1.0).map(|f| f.rise), Some(true));
    }

    fn pitch(tones: &[bool], steps: &[Option<f32>]) -> Pitch {
        Pitch {
            tones: tones.to_vec(),
            steps: steps.to_vec(),
        }
    }

    #[test]
    fn downdrift_does_not_make_a_flat_word_wrong() {
        // heiban (low, high, high): a small rise, then a falling top that is not a step.
        let p = pitch(&[false, true, true], &[Some(1.5), None]);
        assert_eq!(p.fault(1.0), None);
        // The same word said falling right away: the rise went the wrong way.
        let wrong = pitch(&[false, true, true], &[Some(-2.0), None]);
        let fault = wrong.fault(1.0).unwrap();
        assert_eq!((fault.from, fault.to, fault.rise), (0, 1, true));
    }

    #[test]
    fn a_missing_drop_and_unmeasured_steps() {
        // atamadaka (high, low) said low-high.
        let p = pitch(&[true, false], &[Some(2.5)]);
        assert_eq!(p.fault(1.0).map(|f| f.rise), Some(false));
        // A flat reading is not "clearly wrong".
        assert_eq!(pitch(&[true, false], &[Some(0.3)]).fault(1.0), None);
        // An unvoiced side skips its step.
        assert_eq!(pitch(&[true, false], &[None]).fault(1.0), None);
        // Of two wrong steps the worse one is named.
        let both = pitch(&[false, true, false], &[Some(-1.5), Some(3.0)]);
        assert_eq!(both.fault(1.0).map(|f| (f.from, f.rise)), Some((1, false)));
    }

    #[test]
    fn mismatched_input_gives_no_verdict() {
        let (audio, frames) = three_moras(150.0, 200.0, 200.0);
        assert_eq!(measure(&audio, &frames, &[false, true]), None);
        assert_eq!(
            measure(&vec![0.0; 16_000], &frames, &[false, true, true]),
            None
        );
        // Equal tones have no step to judge.
        assert_eq!(measure(&audio, &frames, &[true, true, true]), None);
        // A rise into the last mora is not judged.
        assert_eq!(measure(&audio, &frames[..2], &[false, true]), None);
    }

    #[test]
    fn tracking_three_seconds_is_fast() {
        let audio = tone(saw, 140.0, 3.0);
        let started = std::time::Instant::now();
        let f0 = track(&audio);
        let took = started.elapsed();
        println!("3 s of audio tracked in {took:?}");
        assert!(f0.len() > 250);
        assert!(took.as_millis() < 2_000, "{took:?}");
    }
}
