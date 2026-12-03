//! Mora length: Japanese is mora-timed, so a long vowel, a small っ and a ん each take about as
//! long as any other mora. A learner who cuts them short (おばあさん said as おばさん, きって as
//! きて, こんにちは as こにちは) makes a different word.
//!
//! The alignment gives each mora's length in frames ([`super::ctc::Check::spans`]). Each length
//! mora is compared with the typical mora of the same attempt (the median, so a slow or fast
//! speaker is no problem). Only "too short" is reported: "too long" raised false alarms on
//! synthetic voices and matters least to a beginner.

use super::Limits;
use super::ctc::{Fault, Long, long_kind, moras};

/// Fewest moras worth a timing check (fewer have no typical mora).
const MIN_MORAS: usize = 3;
/// With this many moras the first and last are left out of the median (edges are unreliable:
/// the model starts late and trails off).
const TRIM_EDGES_FROM: usize = 5;

/// How one length mora was timed.
#[derive(Debug, Clone, PartialEq)]
pub struct Measured {
    /// How long it was against the typical mora (1.0 = as long as the others). For a long
    /// vowel this is the vowel's mora and the one before it together, over two typical moras
    /// (the aligner puts a dropped vowel's token inside the next mora, so the vowel alone
    /// looks normal); for っ and ん it is the mora alone.
    pub ratio: f64,
    /// What to say if it was too short.
    pub fault: Fault,
}

/// For each mora of `kana`, the timing of a length mora (`None` for any other mora, for the
/// first and last mora, or when there are too few moras). `frames` are the moras' frame spans.
pub fn measure(kana: &[char], frames: &[(usize, usize)]) -> Vec<Option<Measured>> {
    let spans = moras(kana);
    let n = spans.len();
    let mut out = vec![None; n];
    if n < MIN_MORAS || frames.len() != n {
        return out;
    }
    let len = |i: usize| frame_count(frames, i);
    let typical = typical_frames(frames);
    if typical <= 0.0 {
        return out;
    }
    // The last mora has no end of its own (the model's last frame), the first no start.
    for (i, &(a, _)) in spans.iter().enumerate().take(n - 1).skip(1) {
        let (fault, ratio) = match long_kind(kana, a) {
            Some(Long::Vowel) => (Fault::TooShort, (len(i) + len(i - 1)) / (2.0 * typical)),
            Some(Long::Geminate) => (Fault::MissingPause, len(i) / typical),
            Some(Long::N) => (Fault::MissingN, len(i) / typical),
            None => continue,
        };
        out[i] = Some(Measured { ratio, fault });
    }
    out
}

/// How many frames mora `i` of `frames` lasts.
pub(super) fn frame_count(frames: &[(usize, usize)], i: usize) -> f64 {
    (frames[i].1 - frames[i].0.min(frames[i].1)) as f64
}

/// The typical mora of an attempt, in frames: the median length, with the first and last mora
/// left out of a long one.
pub(super) fn typical_frames(frames: &[(usize, usize)]) -> f64 {
    let n = frames.len();
    let inner = if n >= TRIM_EDGES_FROM { 1..n - 1 } else { 0..n };
    median(inner.map(|i| frame_count(frames, i)).collect())
}

/// The middle value (the mean of the two middle ones for an even count; 0 for none).
fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    match values.len() {
        0 => 0.0,
        n if n % 2 == 1 => values[n / 2],
        n => (values[n / 2 - 1] + values[n / 2]) / 2.0,
    }
}

/// Whether a length mora is too short. Two ways:
/// - a っ or ん alone is far too short (`len_ratio`; a long vowel is never judged on timing
///   alone, its timing was too noisy on the bench);
/// - any length mora is a little short while the sound check already half-suspects it (its
///   "cut short" reading nearly wins, by `len_combo_gain` of the margin).
pub fn too_short(m: &Measured, gain: f64, limits: &Limits) -> bool {
    let vowel = m.fault == Fault::TooShort;
    let alone = !vowel && m.ratio < limits.len_ratio;
    let combo = if vowel {
        limits.len_combo_vowel
    } else {
        limits.len_combo_other
    };
    let combined = gain > limits.margin * limits.len_combo_gain && m.ratio < combo;
    alone || combined
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Strictness;
    use crate::score::ctc::{check, tests::speaking_timed, to_hiragana};

    fn kana(text: &str) -> Vec<char> {
        to_hiragana(text)
    }

    /// The frames of `text` said with each mora held for `frames[i]` frames (plus one blank).
    fn spans(text: &str, frames: &[usize]) -> Vec<(usize, usize)> {
        let parts: Vec<(char, usize)> = text.chars().zip(frames.iter().copied()).collect();
        check(&speaking_timed(&parts), &kana(text)).spans
    }

    #[test]
    fn only_length_moras_inside_a_long_enough_word_are_timed() {
        let target = kana("おばあさんです");
        let frames = spans("おばあさんです", &[3; 7]);
        let timed = measure(&target, &frames);
        let which: Vec<usize> = (0..timed.len()).filter(|&i| timed[i].is_some()).collect();
        assert_eq!(which, [2, 4], "あ and ん; not the first or last mora");
        assert_eq!(timed[2].as_ref().unwrap().fault, Fault::TooShort);
        assert_eq!(timed[4].as_ref().unwrap().fault, Fault::MissingN);
        // Fewer than three moras: nothing to compare with.
        assert!(
            measure(&kana("あい"), &spans("あい", &[3, 3]))
                .iter()
                .all(Option::is_none)
        );
    }

    #[test]
    fn a_squeezed_long_vowel_measures_short_and_an_even_one_does_not() {
        let target = kana("おばあさんです");
        let even = measure(&target, &spans("おばあさんです", &[3; 7]));
        let squeezed = measure(&target, &spans("おばあさんです", &[3, 3, 1, 3, 3, 3, 3]));
        let (even, squeezed) = (even[2].as_ref().unwrap(), squeezed[2].as_ref().unwrap());
        assert!((even.ratio - 1.0).abs() < 0.1, "{}", even.ratio);
        assert!(squeezed.ratio < 0.8, "{}", squeezed.ratio);
    }

    #[test]
    fn a_dropped_small_tsu_or_n_is_too_short_on_its_own() {
        let normal = Strictness::Normal.limits();
        let target = kana("ゆっくりです");
        let frames = spans("ゆっくりです", &[3, 3, 3, 3, 3, 3]);
        let even = measure(&target, &frames)[1].clone().unwrap();
        assert!(!too_short(&even, 0.0, &normal), "{even:?}");
        let squeezed = measure(&target, &spans("ゆっくりです", &[6, 1, 6, 6, 6, 6]))[1]
            .clone()
            .unwrap();
        assert!(squeezed.ratio < normal.len_ratio, "{squeezed:?}");
        assert!(too_short(&squeezed, 0.0, &normal));
    }

    #[test]
    fn a_long_vowel_needs_some_sound_evidence_too() {
        let normal = Strictness::Normal.limits();
        let short = Measured {
            ratio: 0.8,
            fault: Fault::TooShort,
        };
        // Timing alone does not condemn a long vowel; with the sound check nearly agreeing it does.
        assert!(!too_short(&short, 0.0, &normal));
        assert!(!too_short(&short, 1.0, &normal));
        assert!(too_short(&short, 3.0, &normal));
        // Evidence is not enough if the timing is fine.
        let fine = Measured {
            ratio: 1.3,
            fault: Fault::TooShort,
        };
        assert!(!too_short(&fine, 4.0, &normal));
        // Gentle asks for more of both.
        let gentle = Strictness::Gentle.limits();
        assert!(!too_short(&short, 3.0, &gentle));
    }

    #[test]
    fn the_median_ignores_one_odd_mora() {
        assert_eq!(median(vec![3.0, 3.0, 9.0]), 3.0);
        assert_eq!(median(vec![2.0, 4.0]), 3.0);
        assert_eq!(median(vec![]), 0.0);
    }
}
