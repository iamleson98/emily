//! How fluently a sentence was repeated: how fast, whether the learner stopped in the middle of
//! it, and how much of it the model heard on its own.
//!
//! Pure functions over what a [`Check`] already has: the frames of each target mora
//! ([`Check::spans`], one frame is 20 ms; a mora's span runs to the start of the next one, so a
//! pause shows as a mora that is held far longer than the others) and the free decode
//! ([`Check::heard`]). Only a sentence of a few moras whose alignment can be trusted is judged;
//! otherwise there is nothing to say.

use std::ops::RangeInclusive;

use super::ctc::{self, Check};
use super::length::{frame_count, typical_frames};

/// The length of one frame of the model's output, in seconds.
const FRAME_SECS: f64 = 0.02;
/// The fewest moras of a sentence worth judging: a shorter one has no middle to pause in.
const MIN_MORAS: usize = 6;
/// A mora held at least this many times longer than the typical one ...
const PAUSE_RATIO: f64 = 3.0;
/// ... and at least this many seconds longer is followed by a pause.
const PAUSE_SECS: f64 = 0.3;
/// The alignment is trusted when the free decode found at least this share of the target's moras.
const MIN_FOUND: f64 = 0.7;
/// Moras per second no speaker keeps up: outside this the alignment is wrong, not the learner.
const HUMAN_RATE: RangeInclusive<f64> = 2.0..=12.0;

/// A pause inside the sentence.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Gap {
    /// The mora after which the learner stopped (an index into the target's moras).
    pub after: usize,
    /// How long the stop was, beyond a normal mora.
    pub secs: f64,
}

/// What was measured of a repeated sentence.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fluency {
    /// Moras per second, pauses left out.
    pub rate: f64,
    /// The longest pause inside the sentence, if there is one.
    pub gap: Option<Gap>,
    /// The share of the target's moras the free decode found, in order.
    pub found: f64,
}

impl Fluency {
    /// Whether the numbers can be believed: the model heard most of the sentence and the speed
    /// is one a person could speak at.
    pub fn reliable(&self) -> bool {
        self.found >= MIN_FOUND && HUMAN_RATE.contains(&self.rate)
    }
}

/// Measure the sentence of `check`. `None` when it is too short to have a middle, was not an
/// attempt at its target, or has no usable timing.
pub fn measure(check: &Check) -> Option<Fluency> {
    let moras = mora_sounds(&ctc::to_hiragana(&check.target));
    let n = moras.len();
    if n < MIN_MORAS || check.unrelated || check.spans.len() != n {
        return None;
    }
    let typical = typical_frames(&check.spans);
    let secs = (check.spans[n - 1].1 as f64 - check.spans[0].0 as f64) * FRAME_SECS;
    if typical <= 0.0 || secs <= 0.0 {
        return None;
    }
    let len = |i: usize| frame_count(&check.spans, i);
    let gaps: Vec<Gap> = (0..n - 1)
        .filter(|&i| len(i) >= typical * PAUSE_RATIO)
        .map(|after| Gap {
            after,
            secs: (len(after) - typical) * FRAME_SECS,
        })
        .filter(|gap| gap.secs >= PAUSE_SECS)
        .collect();
    // The speed is of the speaking: the pauses are not part of it.
    let speaking = secs - gaps.iter().map(|gap| gap.secs).sum::<f64>();
    let heard = mora_sounds(&ctc::to_hiragana(&check.heard));
    Some(Fluency {
        rate: n as f64 / speaking.max(FRAME_SECS),
        gap: gaps.into_iter().max_by(|a, b| a.secs.total_cmp(&b.secs)),
        found: longest_common(&moras, &heard) as f64 / n as f64,
    })
}

/// The pause to tell the learner about: the longest one inside a sentence whose measurements can
/// be believed. `None` is silence: nothing to say, or not sure enough to say it.
pub fn pause(check: &Check) -> Option<Gap> {
    measure(check).filter(Fluency::reliable)?.gap
}

/// The moras of `kana`, each as the sound it makes (は, へ and を read as they are spoken).
fn mora_sounds(kana: &[char]) -> Vec<String> {
    ctc::moras(kana)
        .into_iter()
        .map(|(a, b)| {
            kana[a..b]
                .iter()
                .map(|&c| match c {
                    'は' => 'わ',
                    'へ' => 'え',
                    'を' => 'お',
                    other => other,
                })
                .collect()
        })
        .collect()
}

/// The length of the longest run of `a` that `b` has in the same order, gaps allowed.
fn longest_common(a: &[String], b: &[String]) -> usize {
    let mut row = vec![0; b.len() + 1];
    for x in a {
        let mut diagonal = 0;
        for (j, y) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = if x == y {
                diagonal + 1
            } else {
                above.max(row[j])
            };
            diagonal = above;
        }
    }
    row[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::score::ctc::tests::paced as said;

    const SENTENCE: &str = "わたしはりんごをたべます";

    #[test]
    fn an_even_sentence_has_no_pause_and_a_rate() {
        let check = said(SENTENCE, SENTENCE, None);
        let fluency = measure(&check).unwrap();
        assert_eq!(fluency.gap, None);
        assert!(fluency.reliable(), "{fluency:?}");
        assert!((fluency.found - 1.0).abs() < 1e-9);
        assert!((fluency.rate - 6.4).abs() < 0.2, "{}", fluency.rate);
        assert_eq!(pause(&check), None);
    }

    #[test]
    fn a_long_hold_inside_the_sentence_is_a_pause_after_that_mora() {
        // 30 extra frames (0.6 s) after は (mora 3).
        let gap = pause(&said(SENTENCE, SENTENCE, Some((3, 30)))).unwrap();
        assert_eq!(gap.after, 3);
        assert!((gap.secs - 0.6).abs() < 0.01, "{}", gap.secs);
        // The speed is of the speaking: the same as without the pause.
        let paced = measure(&said(SENTENCE, SENTENCE, Some((3, 30))))
            .unwrap()
            .rate;
        let even = measure(&said(SENTENCE, SENTENCE, None)).unwrap().rate;
        assert!((paced - even).abs() < 0.2, "{paced} against {even}");
        // A small hold is no pause, and neither is a long last mora (nothing follows it).
        assert_eq!(pause(&said(SENTENCE, SENTENCE, Some((3, 6)))), None);
        let last = SENTENCE.chars().count() - 1;
        assert_eq!(pause(&said(SENTENCE, SENTENCE, Some((last, 30)))), None);
    }

    #[test]
    fn the_longest_of_two_pauses_is_the_one_reported() {
        let mut check = said(SENTENCE, SENTENCE, Some((3, 20)));
        check.spans[7].1 += 40;
        assert_eq!(pause(&check).unwrap().after, 7);
    }

    #[test]
    fn it_is_silent_when_the_alignment_cannot_be_trusted() {
        let paused = Some((3, 30));
        // The model heard something else, or only half of it: the timing means nothing.
        for spoken in ["あいうえおかきくけこさし", "わたしはりんごをかきくけ"]
        {
            assert_eq!(pause(&said(SENTENCE, spoken, paused)), None, "{spoken}");
        }
        let half = said(SENTENCE, "わたしはりんごをかきくけ", paused);
        assert!(measure(&half).is_none_or(|f| f.found < MIN_FOUND));
        // Not an attempt at the sentence.
        let mut check = said(SENTENCE, SENTENCE, paused);
        check.unrelated = true;
        assert_eq!(measure(&check), None);
        // A speed nobody speaks at (here: everything stretched to a crawl).
        let mut crawl = said(SENTENCE, SENTENCE, paused);
        for span in &mut crawl.spans {
            *span = (span.0 * 10, span.1 * 10);
        }
        assert!(!measure(&crawl).unwrap().reliable());
        assert_eq!(pause(&crawl), None);
        // A word is too short to have a middle; a mismatched alignment has no timing.
        assert_eq!(measure(&said("たべます", "たべます", None)), None);
        let mut cut = said(SENTENCE, SENTENCE, paused);
        cut.spans.pop();
        assert_eq!(measure(&cut), None);
    }

    #[test]
    fn the_share_found_counts_the_moras_heard_in_order() {
        let mora = |text: &str| mora_sounds(&ctc::to_hiragana(text));
        assert_eq!(longest_common(&mora("かきくけこ"), &mora("かきくけこ")), 5);
        assert_eq!(longest_common(&mora("かきくけこ"), &mora("かくこ")), 3);
        assert_eq!(longest_common(&mora("かきくけこ"), &mora("こけくきか")), 1);
        assert_eq!(longest_common(&mora("かき"), &[]), 0);
        // The particles are heard as they are spoken.
        assert_eq!(mora("はへを"), mora("わえお"));
    }
}
