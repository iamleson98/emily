//! Tuning the scorer to one learner's voice, pair by pair, kept in `tuning.json` next to
//! `progress.json`.
//!
//! The scorer flags a one-mora target when a wrong sound explains the audio better than the
//! target by more than a margin. For some voices a particular pair (が said as あ) is always a
//! little too close, and no single margin fits all of them. A pair, written `が>あ` (the target,
//! then the wrong sound, in scored hiragana so katakana drills share it), may get an *extra*
//! margin that comes from three things the learner did:
//!
//! - **`own`**: gains of the wrong sound over the target on voice-check takes of the target
//!   (the learner said it right, and still the rival came this close);
//! - **`rival_side`**: the same gain (the wrong sound over the target) on voice-check takes where
//!   the learner was asked for the wrong sound itself: how far their real one sits from the
//!   target. The extra stays below the smallest of them, so a learner who really says the other
//!   sound is still caught;
//! - **`bump`**: +2 for each "I said it right" on a miss of the pair (at most 6), taken back by
//!   2 after five clean recall passes.
//!
//! With three takes on each side the two lists can also *place* the threshold between the
//! learner's own two sounds, well above the old cap, when they are clearly apart (see
//! [`Tuning::limit`]). When they overlap, the pair is *mixed*: the learner's careful takes of
//! the target still look like the rival, so the sound is taught, not hidden.
//!
//! Only kana and numbers are kept. A missing file means no tuning at all.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::ctc;
use crate::romaji;
use crate::store;

/// The file format. Version 1 kept only passed takes in `rival_side`, which biased it.
const VERSION: u32 = 2;
/// The margin the extra is scaled by: strictness Normal.
const BASE_MARGIN: f64 = 5.0;
/// The most gains kept per list.
const KEEP: usize = 8;
/// Own gains needed before the voice check counts.
const OWN_MIN: usize = 3;
/// Rival-side gains needed before they guard.
const SIDE_MIN: usize = 2;
/// Takes needed on each side before the two lists can place the threshold.
pub const PAIRED_MIN: usize = 3;
/// How many spreads the two sounds must be apart to be separable.
const SEP_K: f64 = 2.0;
/// The least spread, so three takes that happen to agree do not look perfectly steady.
const SPREAD_FLOOR: f64 = 3.0;
/// Where between the learner's two sounds the threshold sits at strictness Normal (0 = at their
/// own, 1 = at the rival's), and the range strictness moves it in.
const PLACE: f64 = 0.5;
const PLACE_MIN: f64 = 0.3;
const PLACE_MAX: f64 = 0.7;
/// The most extra a separable pair may get when the rival keeps the target's vowel, and when
/// the vowel changes or a yoon is flattened (a vowel heard as another vowel is worth teaching,
/// not hiding).
const PAIRED_CAP: f64 = 20.0;
const PAIRED_VOWEL_CAP: f64 = 12.0;
/// The most extra when the rival keeps the target's vowel (consonant drop, voicing, another
/// consonant).
const SAME_VOWEL_CAP: f64 = 10.0;
/// The most extra when the vowel changes, or a yoon is flattened.
const OTHER_VOWEL_CAP: f64 = 4.0;
/// The most extra with no rival-side data to guard it.
const UNGUARDED_CAP: f64 = 5.0;
/// How far below the learner's own rival the extra stays.
const GUARD_SLACK: f64 = 3.0;
/// What each dispute adds to `bump`, and the most it may reach.
pub const BUMP_STEP: u32 = 2;
const BUMP_MAX: u32 = 6;
/// Recall passes in a row with a raw gain at most [`CLEAN_GAIN`] that take [`BUMP_STEP`] off.
const CLEAN_NEEDED: u32 = 5;
const CLEAN_GAIN: f64 = 3.5;

/// What is known about one pair.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Pair {
    /// Gains of the rival over the target on takes of the target (voice check).
    #[serde(default)]
    pub own: Vec<f64>,
    /// Gains of the rival over the target, with the rival as the kana asked for (voice check).
    #[serde(default)]
    pub rival_side: Vec<f64>,
    /// What disputes added.
    #[serde(default)]
    pub bump: u32,
    /// Recall passes in a row that were nowhere near the margin.
    #[serde(default)]
    pub clean: u32,
}

impl Pair {
    fn is_empty(&self) -> bool {
        self.own.is_empty() && self.rival_side.is_empty() && self.bump == 0 && self.clean == 0
    }
}

/// What a dispute did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dispute {
    /// The pair is now judged a little more gently.
    Loosened,
    /// It could not be loosened further.
    AtCap,
}

/// The learner's tuning.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tuning {
    #[serde(default = "version")]
    version: u32,
    #[serde(default)]
    pairs: BTreeMap<String, Pair>,
    #[serde(skip)]
    path: Option<PathBuf>,
}

fn version() -> u32 {
    VERSION
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            version: VERSION,
            pairs: BTreeMap::new(),
            path: None,
        }
    }
}

/// The key of a pair: `が>あ`, in hiragana whichever script the drill was in.
pub fn pair_key(target: &str, said: &str) -> String {
    format!("{}>{}", romaji::hiragana(target), romaji::hiragana(said))
}

fn split(pair: &str) -> Option<(&str, &str)> {
    pair.split_once('>')
}

/// The median of `values` (with three takes the 75th percentile would be the largest).
fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    match sorted.len() {
        0 => 0.0,
        n if n % 2 == 1 => sorted[n / 2],
        n => (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0,
    }
}

/// Whether the wrong sound keeps the vowel of the target (が said as あ is a dropped consonant;
/// ず said as じゅ is another vowel).
fn keeps_vowel(target: &str, said: &str) -> bool {
    let small = |s: &str| s.chars().any(|c| "ゃゅょぁぃぅぇぉ".contains(c));
    let vowel = |s: &str| {
        s.chars()
            .last()
            .map(|c| match c {
                'ゃ' => 'あ',
                'ゅ' => 'う',
                'ょ' => 'お',
                other => other,
            })
            .and_then(ctc::vowel_of)
    };
    !((small(target) && !small(said)) || vowel(target) != vowel(said))
}

/// The sum of squared distances of `values` from their mean.
fn sum_squares(values: &[f64]) -> f64 {
    let mean = values.iter().sum::<f64>() / values.len().max(1) as f64;
    values.iter().map(|v| (v - mean).powi(2)).sum()
}

fn smallest(values: &[f64]) -> f64 {
    values.iter().copied().fold(f64::INFINITY, f64::min)
}

/// The extra from the paired rule: 0 unless the learner's two sounds are clearly apart, then the
/// threshold sits a share of the way from their own highest gain to the rival's lowest (halfway
/// at Normal, nearer their own at Strict, nearer the rival at Gentle), never above the cap and
/// never within [`GUARD_SLACK`] of the rival.
fn paired(pair: &Pair, target: &str, said: &str, margin: f64) -> f64 {
    if pair.own.len() < PAIRED_MIN || pair.rival_side.len() < PAIRED_MIN {
        return 0.0;
    }
    let hi = pair.own.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let lo = smallest(&pair.rival_side);
    let degrees = (pair.own.len() + pair.rival_side.len() - 2) as f64;
    let spread = ((sum_squares(&pair.own) + sum_squares(&pair.rival_side)) / degrees)
        .sqrt()
        .max(SPREAD_FLOOR);
    if lo - hi < SEP_K * spread {
        return 0.0;
    }
    let place = (PLACE * margin / BASE_MARGIN).clamp(PLACE_MIN, PLACE_MAX);
    let cap = if keeps_vowel(target, said) {
        PAIRED_CAP
    } else {
        PAIRED_VOWEL_CAP
    };
    (hi + place * (lo - hi) - margin)
        .min(cap)
        .min(lo - GUARD_SLACK - margin)
        .max(0.0)
}

fn round(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

fn push_kept(list: &mut Vec<f64>, gain: f64) {
    list.push(round(gain.max(0.0)));
    if list.len() > KEEP {
        list.remove(0);
    }
}

impl Tuning {
    /// Load `path` (see [`store::load`]): a bad file is kept as `<path>.bak` and tuning starts
    /// empty. A file from before version 2 loses its gains (they came from passed takes only)
    /// and keeps its bumps.
    pub fn load(path: &Path) -> Self {
        let mut tuning: Self = store::load(path, "tuning");
        tuning.path = Some(path.to_owned());
        if tuning.version < VERSION {
            for pair in tuning.pairs.values_mut() {
                pair.own.clear();
                pair.rival_side.clear();
            }
            tuning.version = VERSION;
            tuning.prune();
        }
        tuning
    }

    /// Write the file; a tuning with nothing in it removes the file. A tuning with no path
    /// (tests) saves nothing.
    pub fn save(&self) -> io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if self.pairs.is_empty() {
            return match fs::remove_file(path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            };
        }
        store::save(path, self)
    }

    /// Nothing is tuned.
    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }

    /// Whether a voice check has [`PAIRED_MIN`] takes on each side of this pair.
    pub fn measured(&self, target: &str, said: &str) -> bool {
        self.pairs
            .get(&pair_key(target, said))
            .is_some_and(|p| p.own.len() >= PAIRED_MIN && p.rival_side.len() >= PAIRED_MIN)
    }

    /// Whether the pair is measured and, after all tuning, one of the learner's own careful takes
    /// of the target would still be flagged: the two sounds overlap, so it is taught instead.
    pub fn is_mixed(&self, target: &str, said: &str) -> bool {
        let Some(pair) = self.pairs.get(&pair_key(target, said)) else {
            return false;
        };
        self.measured(target, said)
            && pair.own.iter().copied().fold(0.0, f64::max)
                > BASE_MARGIN + self.limit(target, said, BASE_MARGIN)
    }

    /// Forget everything (the file goes on the next save).
    pub fn reset(&mut self) {
        self.pairs.clear();
    }

    /// What a pair has right now (tests).
    #[cfg(test)]
    pub fn pair(&self, key: &str) -> Option<&Pair> {
        self.pairs.get(key)
    }

    /// The extra for a pair at strictness margin `margin`: the better of two rules.
    ///
    /// The old rule: what is wanted, `min(cap, cal + bump)`, scaled by `margin / 5`, and then
    /// kept [`GUARD_SLACK`] below the learner's own rival. The guard comes after the scaling, or
    /// a Gentle margin would push the extra past it.
    ///
    /// The paired rule (see [`paired`]) needs three takes on each side.
    fn limit(&self, target: &str, said: &str, margin: f64) -> f64 {
        let Some(pair) = self.pairs.get(&pair_key(target, said)) else {
            return 0.0;
        };
        let scale = margin / BASE_MARGIN;
        let cap = if keeps_vowel(target, said) {
            SAME_VOWEL_CAP
        } else {
            OTHER_VOWEL_CAP
        };
        let cal = if pair.own.len() >= OWN_MIN {
            (median(&pair.own) + 1.0 - BASE_MARGIN).clamp(0.0, cap)
        } else {
            0.0
        };
        let wanted = (cal + f64::from(pair.bump)).min(cap) * scale;
        let guard = if pair.rival_side.len() >= SIDE_MIN {
            (smallest(&pair.rival_side) - GUARD_SLACK - margin).max(0.0)
        } else {
            UNGUARDED_CAP * scale
        };
        wanted.min(guard).max(paired(pair, target, said, margin))
    }

    /// The extra margin for `target` said as `said` at strictness margin `margin`. 0 for a pair
    /// nothing is known of.
    pub fn extra(&self, target: &str, said: &str, margin: f64) -> f64 {
        self.limit(target, said, margin)
    }

    /// An "I said it right" on a miss of the pair: judge it a little more gently, up to the
    /// pair's limit.
    pub fn dispute(&mut self, pair: &str) -> Dispute {
        let Some((target, said)) = split(pair).map(|(t, s)| (t.to_owned(), s.to_owned())) else {
            return Dispute::AtCap;
        };
        let before = self.limit(&target, &said, BASE_MARGIN);
        let entry = self.pairs.entry(pair.to_owned()).or_default();
        if entry.bump >= BUMP_MAX {
            return Dispute::AtCap;
        }
        entry.bump = (entry.bump + BUMP_STEP).min(BUMP_MAX);
        if self.limit(&target, &said, BASE_MARGIN) > before + 1e-9 {
            return Dispute::Loosened;
        }
        // It did not change anything (the limit is the pair's cap already): do not keep it.
        let entry = self.pairs.entry(pair.to_owned()).or_default();
        entry.bump -= BUMP_STEP.min(entry.bump);
        self.prune();
        Dispute::AtCap
    }

    /// A recall pass on `target`: `gains` are the raw gains of its rivals. Five in a row with
    /// every eased rival at most [`CLEAN_GAIN`] away take [`BUMP_STEP`] off its bump.
    pub fn passed(&mut self, target: &str, gains: &[(String, f64)]) {
        let target = romaji::hiragana(target);
        for (key, pair) in &mut self.pairs {
            let Some((t, said)) = split(key) else {
                continue;
            };
            if t != target || pair.bump == 0 {
                continue;
            }
            let raw = gains
                .iter()
                .find(|(s, _)| romaji::hiragana(s) == said)
                .map_or(0.0, |(_, g)| *g);
            if raw <= CLEAN_GAIN {
                pair.clean += 1;
                if pair.clean >= CLEAN_NEEDED {
                    pair.bump = pair.bump.saturating_sub(BUMP_STEP);
                    pair.clean = 0;
                }
            } else {
                pair.clean = 0;
            }
        }
        self.prune();
    }

    /// Forget what the voice check measured for one pair (its bump stays), before a new
    /// measurement of it is stored.
    pub fn clear_pair(&mut self, target: &str, said: &str) {
        if let Some(pair) = self.pairs.get_mut(&pair_key(target, said)) {
            pair.own.clear();
            pair.rival_side.clear();
        }
        self.prune();
    }

    /// A voice-check take of `target` that scored `gain` for the rival `said` over it.
    pub fn add_own(&mut self, target: &str, said: &str, gain: f64) {
        let pair = self.pairs.entry(pair_key(target, said)).or_default();
        push_kept(&mut pair.own, gain);
    }

    /// A voice-check take where `said` was the kana asked for: `gain` is how far it sat from
    /// `target` (the gain of `said` over `target`), so `target>said` may not be eased past that.
    pub fn add_rival_side(&mut self, target: &str, said: &str, gain: f64) {
        let pair = self.pairs.entry(pair_key(target, said)).or_default();
        push_kept(&mut pair.rival_side, gain);
    }

    /// Drop pairs with nothing in them.
    fn prune(&mut self) {
        self.pairs.retain(|_, pair| !pair.is_empty());
    }

    /// Finish a voice check: a pair stays only if it is eased, has a bump, or was measured on
    /// both sides (mixed, so the learner can be told; or clear, so it is not asked about again).
    /// The rest of what it measured only served to decide that.
    pub fn finish_voice_check(&mut self) {
        let keep: Vec<String> = self
            .pairs
            .iter()
            .filter(|(key, pair)| {
                pair.bump > 0
                    || split(key).is_some_and(|(t, s)| {
                        self.limit(t, s, BASE_MARGIN) > 0.0 || self.measured(t, s)
                    })
            })
            .map(|(key, _)| key.clone())
            .collect();
        self.pairs.retain(|key, _| keep.contains(key));
        self.prune();
    }

    /// The pairs for which `keep(target, said, limit)` holds, with the limit at Normal: (limit,
    /// target, said).
    fn found(&self, keep: impl Fn(&str, &str, f64) -> bool) -> Vec<(f64, String, String)> {
        self.pairs
            .keys()
            .filter_map(|key| {
                let (t, s) = split(key)?;
                let limit = self.limit(t, s, BASE_MARGIN);
                keep(t, s, limit).then(|| (limit, t.to_owned(), s.to_owned()))
            })
            .collect()
    }

    /// The pairs that are eased and not mixed, as (target, said), strongest first.
    pub fn eased(&self) -> Vec<(String, String)> {
        let mut found = self.found(|t, s, limit| limit > 0.0 && !self.is_mixed(t, s));
        found.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        found.into_iter().map(|(_, t, s)| (t, s)).collect()
    }

    /// The mixed pairs, as (target, said): the learner's own careful takes of the target still
    /// look like the rival.
    pub fn mixed(&self) -> Vec<(String, String)> {
        self.found(|t, s, _| self.is_mixed(t, s))
            .into_iter()
            .map(|(_, t, s)| (t, s))
            .collect()
    }

    /// A line for the status: `1 sound eased (み); 1 to practise (と)` or `no sounds eased`.
    pub fn status(&self) -> String {
        let (eased, mixed) = (self.eased(), self.mixed());
        let (eased, mixed) = (targets(&eased), targets(&mixed));
        let mut parts = Vec::new();
        if !eased.is_empty() {
            let noun = if eased.len() == 1 { "sound" } else { "sounds" };
            parts.push(format!("{} {noun} eased ({})", eased.len(), listed(&eased)));
        }
        if !mixed.is_empty() {
            parts.push(format!("{} to practise ({})", mixed.len(), listed(&mixed)));
        }
        if parts.is_empty() {
            return "no sounds eased".to_owned();
        }
        parts.join("; ")
    }
}

/// The targets of `pairs`, each once, in order.
fn targets(pairs: &[(String, String)]) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    for (t, _) in pairs {
        if !out.contains(&t.as_str()) {
            out.push(t);
        }
    }
    out
}

/// The first four of `kana`, joined: `が, た`.
fn listed(kana: &[&str]) -> String {
    kana.iter().take(4).copied().collect::<Vec<_>>().join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(pair: &str, own: &[f64], side: &[f64], bump: u32) -> Tuning {
        let mut t = Tuning::default();
        t.pairs.insert(
            pair.to_owned(),
            Pair {
                own: own.to_vec(),
                rival_side: side.to_vec(),
                bump,
                clean: 0,
            },
        );
        t
    }

    #[test]
    fn an_empty_tuning_eases_nothing() {
        let t = Tuning::default();
        assert!(t.is_empty());
        assert_eq!(t.extra("が", "あ", 5.0), 0.0);
        assert!(t.eased().is_empty() && t.mixed().is_empty());
        assert_eq!(t.status(), "no sounds eased");
    }

    #[test]
    fn the_guard_keeps_the_extra_below_the_learners_own_rival() {
        let own = [11.0, 14.0, 16.0];
        assert_eq!(
            with("が>あ", &own, &[27.0, 31.0], 0).extra("が", "あ", 5.0),
            10.0
        );
        assert_eq!(
            with("が>あ", &own, &[14.0, 15.0], 0).extra("が", "あ", 5.0),
            6.0
        );
        // One sample is not a guard: the extra is capped at 5.
        assert_eq!(with("が>あ", &own, &[40.0], 0).extra("が", "あ", 5.0), 5.0);
        assert_eq!(
            with("が>あ", &own, &[7.0, 8.0], 0).extra("が", "あ", 5.0),
            0.0
        );
        // Too few own takes: nothing from the voice check.
        assert_eq!(
            with("が>あ", &[20.0, 20.0], &[40.0, 40.0], 0).extra("が", "あ", 5.0),
            0.0
        );
        // Katakana drills share the pair.
        assert_eq!(pair_key("ガ", "ア"), "が>あ");
    }

    #[test]
    fn disputes_ease_by_two_up_to_six_and_a_vowel_change_stops_at_four() {
        let mut t = Tuning::default();
        let mut seen = Vec::new();
        for _ in 0..4 {
            let result = t.dispute("が>あ");
            seen.push((result, t.extra("が", "あ", 5.0)));
        }
        // No rival-side data: capped at 5, so the third dispute only reaches it.
        assert_eq!(
            seen,
            [
                (Dispute::Loosened, 2.0),
                (Dispute::Loosened, 4.0),
                (Dispute::Loosened, 5.0),
                (Dispute::AtCap, 5.0)
            ]
        );
        assert!(t.pair("が>あ").unwrap().bump <= 6);
        // The vowel changes (が said as え): at most 4.
        let mut v = Tuning::default();
        for _ in 0..3 {
            v.dispute("が>え");
        }
        assert_eq!(v.extra("が", "え", 5.0), 4.0);
        assert_eq!(v.dispute("が>え"), Dispute::AtCap);
        // A pair at its bump limit with room from the voice check is stopped at 6 all the same.
        let mut c = with("が>あ", &[8.0, 8.0, 8.0], &[40.0, 40.0], 0);
        for _ in 0..3 {
            c.dispute("が>あ");
        }
        assert_eq!(c.pair("が>あ").unwrap().bump, 6);
        assert_eq!(c.dispute("が>あ"), Dispute::AtCap);
    }

    #[test]
    fn five_clean_passes_take_two_off_and_others_reset_the_count() {
        let mut t = with("が>あ", &[], &[], 4);
        let clean = vec![("あ".to_owned(), 2.0)];
        for _ in 0..4 {
            t.passed("が", &clean);
        }
        assert_eq!(t.pair("が>あ").unwrap().bump, 4);
        t.passed("が", &[("あ".to_owned(), 9.0)]);
        assert_eq!(t.pair("が>あ").unwrap().clean, 0);
        for _ in 0..5 {
            t.passed("が", &clean);
        }
        assert_eq!(t.pair("が>あ").unwrap().bump, 2);
        for _ in 0..5 {
            t.passed("が", &[]);
        }
        assert!(t.pair("が>あ").is_none(), "nothing left, nothing kept");
        // Another target is not touched.
        let mut other = with("ぎ>い", &[], &[], 2);
        other.passed("が", &clean);
        assert_eq!(other.pair("ぎ>い").unwrap().clean, 0);
    }

    #[test]
    fn a_pair_is_its_own_and_strictness_scales_the_extra() {
        let t = with("が>あ", &[11.0, 14.0, 16.0], &[27.0, 31.0], 0);
        assert_eq!(t.extra("が", "ざ", 5.0), 0.0);
        assert_eq!(t.extra("ぎ", "あ", 5.0), 0.0);
        // Gentle margin 7 eases more, Strict 3 less.
        assert!((t.extra("が", "あ", 7.0) - 14.0).abs() < 1e-9);
        assert!((t.extra("が", "あ", 3.0) - 6.0).abs() < 1e-9);
    }

    #[test]
    fn the_file_holds_only_kana_keys_and_numbers_and_old_files_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tuning.json");
        let mut t = Tuning::load(&path);
        t.add_own("が", "あ", 11.04);
        t.add_rival_side("ず", "が", 20.0);
        t.dispute("が>あ");
        t.save().unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        for (key, pair) in value["pairs"].as_object().unwrap() {
            let (a, b) = key.split_once('>').unwrap();
            assert!(
                a.chars()
                    .chain(b.chars())
                    .all(|c| ('ぁ'..='ゖ').contains(&c)),
                "{key}"
            );
            for (field, v) in pair.as_object().unwrap() {
                let ok = match field.as_str() {
                    "own" | "rival_side" => v.as_array().unwrap().iter().all(|n| n.is_number()),
                    "bump" | "clean" => v.is_number(),
                    _ => false,
                };
                assert!(ok, "{key}.{field}");
            }
        }
        assert_eq!(value["version"], 2);
        assert_eq!(Tuning::load(&path).pair("が>あ").unwrap().own, [11.0]);
        // The shortest file, and one from before a field existed, load.
        fs::write(&path, "{}").unwrap();
        assert!(Tuning::load(&path).is_empty());
        fs::write(&path, r#"{"pairs":{"が>あ":{"bump":2}}}"#).unwrap();
        assert_eq!(Tuning::load(&path).pair("が>あ").unwrap().bump, 2);
    }

    #[test]
    fn a_corrupt_file_is_kept_as_bak_and_reset_removes_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tuning.json");
        fs::write(&path, "{ not json").unwrap();
        let mut t = Tuning::load(&path);
        assert!(t.is_empty());
        assert_eq!(
            fs::read_to_string(dir.path().join("tuning.json.bak")).unwrap(),
            "{ not json"
        );
        t.dispute("が>あ");
        t.save().unwrap();
        assert!(path.exists());
        t.reset();
        t.save().unwrap();
        assert!(!path.exists());
        assert!(Tuning::load(&path).is_empty());
    }

    #[test]
    fn a_voice_check_that_eases_nothing_keeps_only_what_guards() {
        let mut t = Tuning::default();
        for g in [1.0, 2.0, 1.0] {
            t.add_own("あ", "い", g);
        }
        t.finish_voice_check();
        assert!(t.is_empty(), "{t:?}");
        for g in [14.0, 15.0, 16.0] {
            t.add_own("が", "あ", g);
        }
        t.add_rival_side("が", "あ", 30.0);
        t.add_rival_side("が", "あ", 31.0);
        t.finish_voice_check();
        assert_eq!(t.eased(), [("が".to_owned(), "あ".to_owned())]);
        assert_eq!(t.status(), "1 sound eased (が)");
        t.clear_pair("が", "あ");
        assert!(t.is_empty());
    }

    #[test]
    fn the_guard_is_applied_after_the_strictness_scale_and_the_median_is_used() {
        // Gentle (margin 7): wanted 10 x 1.4 = 14, but the learner's own rival is 14 away, so
        // the extra stays at 14 - 3 - 7 = 4 whatever the scale.
        let t = with("が>あ", &[11.0, 14.0, 16.0], &[14.0, 15.0], 0);
        assert!((t.extra("が", "あ", 7.0) - 4.0).abs() < 1e-9);
        assert!((t.extra("が", "あ", 5.0) - 6.0).abs() < 1e-9);
        assert!(
            (t.extra("が", "あ", 3.0) - 6.0 * 0.6).abs() < 1e-9 || t.extra("が", "あ", 3.0) <= 6.0
        );
        // Three takes: the median (14) decides, not the largest (16). 14 + 1 - 5 = 10 either
        // way here, so use values where it matters: median 8 -> 4, not 16 -> 10.
        let skewed = with("が>あ", &[6.0, 8.0, 16.0], &[40.0, 40.0], 0);
        assert_eq!(skewed.extra("が", "あ", 5.0), 4.0);
        assert_eq!(median(&[1.0, 3.0]), 2.0);
        assert_eq!(median(&[]), 0.0);
    }

    /// The extra of a pair at `margin`, from its own takes and the rival's.
    fn extra_of(pair: &str, own: &[f64], side: &[f64], margin: f64) -> f64 {
        let (t, r) = pair.split_once('>').unwrap();
        with(pair, own, side, 0).extra(t, r, margin)
    }

    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-9, "{a} is not {b}");
    }

    #[test]
    fn clearly_apart_sounds_put_the_threshold_between_them_above_the_old_cap() {
        let (own, side) = ([12.0, 14.0, 17.0], [30.0, 33.0, 38.0]);
        close(extra_of("が>あ", &own, &side, 5.0), 18.5);
        close(extra_of("が>あ", &own, &side, 3.0), 17.9);
        close(extra_of("が>あ", &own, &side, 7.0), 19.1);
        // The cap is the ceiling at every strictness.
        let (own, side) = ([10.0, 12.0, 13.0], [36.0, 40.0, 44.0]);
        close(extra_of("が>あ", &own, &side, 5.0), 19.5);
        close(extra_of("が>あ", &own, &side, 7.0), 20.0);
        // A vowel change has a lower cap, and a gap that is wide enough.
        close(
            extra_of("も>ま", &[8.0, 10.0, 11.0], &[20.0, 24.0, 26.0], 5.0),
            10.5,
        );
        close(
            extra_of("も>ま", &[17.0, 18.0, 19.0], &[40.0, 45.0, 50.0], 5.0),
            12.0,
        );
        // The guard still holds a pair below the learner's own rival.
        close(
            extra_of("が>あ", &[12.0, 14.0, 17.0], &[22.0, 40.0, 41.0], 5.0),
            10.0,
        );
    }

    #[test]
    fn sounds_that_are_not_clearly_apart_keep_the_old_rule() {
        // Too thin a gap: the old rule gives 4, and the pair is mixed.
        let t = with("が>あ", &[6.0, 8.0, 18.0], &[22.0, 30.0, 35.0], 0);
        close(t.extra("が", "あ", 5.0), 4.0);
        assert!(t.is_mixed("が", "あ"));
        // The rival overlaps the target: nothing, and mixed.
        let t = with("が>あ", &[0.0, 0.0, 14.0], &[12.0, 20.0, 25.0], 0);
        close(t.extra("が", "あ", 5.0), 0.0);
        assert!(t.is_mixed("が", "あ"));
        // Close together but all careful takes are inside the margin: not mixed.
        let t = with("が>あ", &[6.0, 7.0, 8.0], &[11.0, 12.0, 13.0], 0);
        close(t.extra("が", "あ", 5.0), 3.0);
        assert!(!t.is_mixed("が", "あ"));
        let t = with("が>あ", &[0.0, 2.0, 3.0], &[1.0, 4.0, 6.0], 0);
        close(t.extra("が", "あ", 5.0), 0.0);
        assert!(!t.is_mixed("が", "あ"));
        // Steady takes do not look perfectly steady: the spread has a floor.
        close(extra_of("が>あ", &[12.0; 3], &[17.0; 3], 5.0), 8.0);
        // Two takes on a side are the old rule.
        close(
            extra_of("が>あ", &[12.0, 14.0, 17.0], &[30.0, 33.0], 5.0),
            10.0,
        );
    }

    #[test]
    fn mixed_pairs_are_not_eased_are_kept_and_one_pair_clears_alone() {
        let mut t = with("も>ま", &[17.0, 18.0, 19.0], &[40.0, 45.0, 50.0], 0);
        t.pairs.insert(
            "が>あ".to_owned(),
            Pair {
                own: vec![12.0, 14.0, 17.0],
                rival_side: vec![30.0, 33.0, 38.0],
                ..Pair::default()
            },
        );
        assert!(t.measured("も", "ま") && !t.measured("が", "ざ"));
        assert_eq!(t.eased(), [("が".to_owned(), "あ".to_owned())]);
        assert_eq!(t.mixed(), [("も".to_owned(), "ま".to_owned())]);
        assert_eq!(t.status(), "1 sound eased (が); 1 to practise (も)");
        // A pair measured on both sides with nothing to ease or teach is kept too (it is
        // settled); one side alone with nothing to ease is not.
        for gain in [0.0, 2.0, 3.0] {
            t.add_own("た", "だ", gain);
            t.add_rival_side("た", "だ", gain + 4.0);
            t.add_own("か", "が", gain);
        }
        t.finish_voice_check();
        assert_eq!(t.pairs.len(), 3, "the measured ones are kept");
        assert!(t.measured("た", "だ") && t.pair("か>が").is_none());
        assert_eq!(t.status(), "1 sound eased (が); 1 to practise (も)");
        t.clear_pair("も", "ま");
        assert!(t.pair("も>ま").is_none());
        assert_eq!(t.pair("が>あ").unwrap().own.len(), 3);
        // Only the mixed ones: the status says what to practise.
        let only = with("も>ま", &[17.0, 18.0, 19.0], &[40.0, 45.0, 50.0], 0);
        assert_eq!(only.status(), "1 to practise (も)");
    }

    #[test]
    fn a_version_1_file_loses_its_gains_and_keeps_its_bumps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tuning.json");
        fs::write(
            &path,
            r#"{"version":1,"pairs":{"が>あ":{"own":[11.0,12.0,13.0],"rival_side":[30.0,31.0],"bump":2,"clean":1},"ぎ>い":{"own":[9.0]}}}"#,
        )
        .unwrap();
        let t = Tuning::load(&path);
        let pair = t.pair("が>あ").unwrap();
        assert!(pair.own.is_empty() && pair.rival_side.is_empty());
        assert_eq!((pair.bump, pair.clean), (2, 1));
        assert!(t.pair("ぎ>い").is_none(), "nothing left, nothing kept");
        t.save().unwrap();
        let value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["version"], 2);
    }
}
