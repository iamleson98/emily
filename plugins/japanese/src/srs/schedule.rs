//! When an item is due again: the FSRS scheduler (Free Spaced Repetition Scheduler, version 5),
//! with the published default weights of the open reference implementation
//! (open-spaced-repetition). Pure: the caller passes today's date, so the schedule is
//! deterministic in tests.
//!
//! Each item has a **stability** `s` (the days after which the chance of recalling it falls to
//! 90%) and a **difficulty** `d` (1 easy to 10 hard). An answer grades the recall as [`Grade`]
//! Again, Hard or Good and updates both. A file from before the scheduler has a Leitner `box`
//! instead: it is read once to start the stability and never written again.
//!
//! Two choices of this tutor: an item's first answer is due the next day whatever its stability
//! (the drill that taught it was the learning step), and no wait is longer than a year.

use chrono::{Days, NaiveDate};

use super::Entry;

/// How well an item was recalled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grade {
    /// Forgotten, or the answer had to be shown.
    Again = 1,
    /// Right, but after a cue, a second ask, or the learner's own word that it was right.
    Hard = 2,
    /// A clean recall.
    Good = 3,
}

/// The days of the Leitner boxes (`box 1` is a day), read from files of the older tutor.
pub const INTERVALS: [u64; 7] = [0, 1, 2, 4, 7, 15, 30];

/// The published default weights of FSRS-5.
const W: [f64; 19] = [
    0.40255, 1.18385, 3.173, 15.69105, 7.1949, 0.5345, 1.4604, 0.0046, 1.54575, 0.1192, 1.01925,
    1.9395, 0.11, 0.29605, 2.2698, 0.2315, 2.9898, 0.51655, 0.6621,
];

/// How the chance of recall decays with time: `R = (1 + FACTOR * t / s) ^ DECAY`.
const DECAY: f64 = -0.5;
const FACTOR: f64 = 19.0 / 81.0;

/// The least and the most a stability can be, in days.
const S_MIN: f64 = 0.01;
const S_MAX: f64 = 36_500.0;

/// The longest wait, in days.
const MAX_DAYS: f64 = 365.0;

/// What is remembered about an item, as the formulas use it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Memory {
    stability: f64,
    difficulty: f64,
    last: NaiveDate,
}

/// The chance of recalling an item `days` after its last answer when its stability is `s`.
fn retrievability(days: f64, s: f64) -> f64 {
    (1.0 + FACTOR * days / s).powf(DECAY)
}

/// The stability after the first answer.
fn first_stability(grade: Grade) -> f64 {
    W[grade as usize - 1]
}

/// The difficulty after the first answer (grade 1 to 4; Easy is not used here but the damping
/// of later answers is toward its value).
fn first_difficulty(grade: usize) -> f64 {
    W[4] - (W[5] * (grade as f64 - 1.0)).exp() + 1.0
}

/// The difficulty after an answer: moved by the grade, damped near 10, pulled toward the value of
/// an easy first answer.
fn next_difficulty(d: f64, grade: Grade) -> f64 {
    let moved = d - W[6] * (grade as i32 as f64 - 3.0) * (10.0 - d) / 9.0;
    (W[7] * first_difficulty(4) + (1.0 - W[7]) * moved).clamp(1.0, 10.0)
}

/// The stability after a successful recall at retrievability `r`.
fn recall_stability(m: &Memory, r: f64, grade: Grade) -> f64 {
    let hard = if grade == Grade::Hard { W[15] } else { 1.0 };
    let gain = W[8].exp()
        * (11.0 - m.difficulty)
        * m.stability.powf(-W[9])
        * ((W[10] * (1.0 - r)).exp() - 1.0)
        * hard;
    m.stability * (1.0 + gain)
}

/// The stability after forgetting at retrievability `r`: lower than before.
fn forget_stability(m: &Memory, r: f64) -> f64 {
    let s = W[11]
        * m.difficulty.powf(-W[12])
        * ((m.stability + 1.0).powf(W[13]) - 1.0)
        * (W[14] * (1.0 - r)).exp();
    // As in the reference: a lapse never leaves more than the stability before it, damped.
    s.min(m.stability / (W[17] * W[18]).exp())
}

/// The stability after an answer given the same day as the last one.
fn same_day_stability(s: f64, grade: Grade) -> f64 {
    let next = s * (W[17] * (grade as i32 as f64 - 3.0 + W[18])).exp();
    if grade == Grade::Good {
        next.max(s)
    } else {
        next
    }
}

/// What an entry remembers. An entry from before the scheduler (no stability) is read from its
/// box: the stability is the box's wait, the difficulty follows how often it was wrong, and the
/// last answer was one wait before it fell due.
fn memory(entry: &Entry) -> Memory {
    if entry.s > 0.0 {
        let last = entry.last.unwrap_or(entry.first);
        return Memory {
            stability: entry.s,
            difficulty: entry.d.clamp(1.0, 10.0),
            last,
        };
    }
    let days = INTERVALS[usize::from(entry.level).min(INTERVALS.len() - 1)];
    let asked = f64::from(entry.correct + entry.wrong).max(1.0);
    Memory {
        stability: (days as f64).max(1.0),
        difficulty: 3.0 + 6.0 * f64::from(entry.wrong) / asked,
        last: entry
            .due
            .checked_sub_days(Days::new(days))
            .unwrap_or(entry.first),
    }
}

/// The day of the last answer: recorded, or worked out from the box for an older entry.
pub fn last_answered(entry: &Entry) -> Option<NaiveDate> {
    (entry.level >= 1 || entry.s > 0.0).then(|| memory(entry).last)
}

/// The entry after an answer graded `grade` on `today`. `before` is `None` for a new item.
pub fn next(before: Option<&Entry>, grade: Grade, today: NaiveDate) -> Entry {
    let (stability, difficulty) = match before {
        None => (
            first_stability(grade),
            first_difficulty(grade as usize).clamp(1.0, 10.0),
        ),
        Some(entry) => {
            let m = memory(entry);
            let elapsed = (today - m.last).num_days().max(0) as f64;
            let difficulty = next_difficulty(m.difficulty, grade);
            let stability = if elapsed < 1.0 {
                same_day_stability(m.stability, grade)
            } else {
                let r = retrievability(elapsed, m.stability);
                match grade {
                    Grade::Again => forget_stability(&m, r),
                    _ => recall_stability(&m, r, grade),
                }
            };
            // A value that is not a number must never reach the file: keep what was.
            let stability = if stability.is_finite() {
                stability
            } else {
                m.stability
            };
            (stability.clamp(S_MIN, S_MAX), difficulty)
        }
    };
    let days = match (before, grade) {
        (None, _) | (_, Grade::Again) => 1.0,
        _ => stability.round().clamp(1.0, MAX_DAYS),
    };
    let right = u32::from(grade != Grade::Again);
    let mut entry = before.cloned().unwrap_or(Entry {
        level: 0,
        due: today,
        first: today,
        correct: 0,
        wrong: 0,
        s: 0.0,
        d: 0.0,
        last: None,
    });
    entry.correct += right;
    entry.wrong += 1 - right;
    entry.s = stability;
    entry.d = difficulty;
    entry.last = Some(today);
    let due = today
        .checked_add_days(Days::new(days as u64))
        .unwrap_or(today);
    // Said again the same day, a right answer never pushes the next review further out: the
    // second sitting of a lesson is not a review.
    let again_today = before.is_some_and(|b| memory(b).last >= today);
    entry.due = match before {
        Some(b) if again_today && right == 1 => due.min(b.due),
        _ => due,
    };
    entry
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::srs::Progress;

    fn day(d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, d).unwrap()
    }

    fn near(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-3, "{a} is not {b}");
    }

    /// The numbers of the reference implementation with its default weights: the first stability
    /// of each grade is the weight itself, the first difficulty of a Good is 5.2824, and a recall
    /// at the wait of its stability has a 90% chance.
    #[test]
    fn the_first_answer_and_the_decay_match_the_reference() {
        for (grade, stability) in [
            (Grade::Again, 0.40255),
            (Grade::Hard, 1.18385),
            (Grade::Good, 3.173),
        ] {
            near(first_stability(grade), stability);
        }
        for (grade, difficulty) in [(1, 7.1949), (2, 6.4883), (3, 5.2824), (4, 3.2245)] {
            near(first_difficulty(grade), difficulty);
        }
        near(retrievability(3.0, 3.0), 0.9);
        near(retrievability(1.0, 3.173), 0.96497);
    }

    /// Reference values worked out from the published formulas in an independent implementation
    /// (Python, the same weights), for a Good first answer and a review 3 days later.
    #[test]
    fn a_review_moves_stability_and_difficulty_as_the_reference_does() {
        let first = next(None, Grade::Good, day(1));
        near(first.s, 3.173);
        near(first.d, 5.2824);
        let m = Memory {
            stability: 3.173,
            difficulty: 5.2824,
            last: day(1),
        };
        let r = retrievability(3.0, m.stability);
        near(recall_stability(&m, r, Grade::Good), 10.7389);
        near(recall_stability(&m, r, Grade::Hard), 4.9245);
        near(forget_stability(&m, r), 1.0556);
        near(next_difficulty(5.2824, Grade::Good), 5.2730);
        near(next_difficulty(5.2824, Grade::Hard), 6.0350);
        near(next_difficulty(5.2824, Grade::Again), 6.7969);
        near(same_day_stability(3.173, Grade::Good), 4.4669);
        near(same_day_stability(3.173, Grade::Again), 1.5898);
    }

    #[test]
    fn a_new_item_is_due_the_next_day_whatever_the_grade() {
        for grade in [Grade::Again, Grade::Hard, Grade::Good] {
            let entry = next(None, grade, day(1));
            assert_eq!(entry.due, day(2), "{grade:?}");
            assert_eq!(entry.last, Some(day(1)));
            assert_eq!(entry.first, day(1));
        }
    }

    #[test]
    fn clean_answers_on_the_due_day_space_out_to_a_year_at_most() {
        let mut p = Progress::default();
        let mut today = day(1);
        let mut gaps = Vec::new();
        for _ in 0..9 {
            p.record("水", true, today);
            let due = p.get("水").unwrap().due;
            gaps.push((due - today).num_days());
            today = due;
        }
        assert_eq!(gaps[..4], [1, 6, 20, 60]);
        assert!(gaps.windows(2).all(|w| w[0] <= w[1]), "{gaps:?}");
        assert_eq!(gaps[8], 365);
        let e = p.get("水").unwrap();
        assert_eq!((e.correct, e.wrong), (9, 0));
    }

    #[test]
    fn a_wrong_answer_falls_back_to_a_day_and_lowers_the_stability() {
        let mut p = Progress::default();
        for _ in 0..4 {
            p.record("水", true, day(1));
        }
        let before = p.get("水").unwrap().clone();
        p.record("水", false, day(10));
        let e = p.get("水").unwrap();
        assert_eq!(e.due, day(11));
        assert!(e.s < before.s, "{} {}", e.s, before.s);
        assert_eq!((e.wrong, e.first), (1, day(1)));
    }

    #[test]
    fn repeating_a_lesson_the_same_day_does_not_push_the_review_out() {
        let mut p = Progress::default();
        for _ in 0..4 {
            p.record("水", true, day(1));
        }
        assert_eq!(p.get("水").unwrap().due, day(2));
        // A same-day lapse is still due the next day.
        p.record("水", false, day(1));
        assert_eq!(p.get("水").unwrap().due, day(2));
    }

    #[test]
    fn a_lapse_is_damped_and_a_same_day_hard_has_no_floor() {
        let m = Memory {
            stability: 3.173,
            difficulty: 5.2824,
            last: day(1),
        };
        near(
            forget_stability(&m, retrievability(3.0, m.stability)),
            1.0556f64.min(3.173 / (W[17] * W[18]).exp()),
        );
        assert!(same_day_stability(3.173, Grade::Hard) < 3.173);
        assert!(same_day_stability(3.173, Grade::Good) >= 3.173);
    }

    #[test]
    fn a_hard_answer_grows_the_stability_less_than_a_good_one() {
        let first = next(None, Grade::Good, day(1));
        let good = next(Some(&first), Grade::Good, day(4));
        let hard = next(Some(&first), Grade::Hard, day(4));
        assert!(hard.s < good.s && hard.d > good.d);
        assert_eq!((hard.correct, hard.wrong), (2, 0));
    }

    #[test]
    fn an_old_entry_is_read_from_its_box_and_keeps_its_counts() {
        let old: Entry = serde_json::from_str(
            r#"{"box":4,"due":"2026-12-10","first":"2026-12-01","correct":5,"wrong":1}"#,
        )
        .unwrap();
        let m = memory(&old);
        near(m.stability, 7.0);
        near(m.difficulty, 3.0 + 6.0 / 6.0);
        assert_eq!(m.last, day(3));
        assert_eq!(last_answered(&old), Some(day(3)));
        // The next answer, on the due day, builds on it and writes the new fields.
        let later = next(Some(&old), Grade::Good, day(10));
        assert!(later.s > 7.0 && later.s < MAX_DAYS);
        assert_eq!(later.last, Some(day(10)));
        assert_eq!((later.correct, later.wrong), (6, 1));
    }
}
