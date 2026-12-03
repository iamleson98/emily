//! The opt-in voice check: about ninety seconds of single kana said after Emily, nothing graded,
//! to measure how this learner's voice sits between the two sounds of each pair the scorer keeps
//! mixing up (see [`crate::score::tune`]).
//!
//! The pairs are the learner's most missed wrong-sound mix-ups (`み` heard as `び`). Both kana of
//! each pair are asked, three times each, interleaved. A take of either kana is scored as an
//! attempt at the pair's *target*, and the one number kept is the gain of the rival over it: low
//! on takes of the target, high on takes of the rival. Only numbers are kept. The audio is
//! scored where it is heard and dropped; nothing of it reaches the disk or even this struct.

use emily_plugin::{Card, Glyph, Tone};

use crate::engine::Drill;
use crate::kana::tips;
use crate::romaji;
use crate::score::tune::{PAIRED_MIN, pair_key};
use crate::score::{Check, Fault, Tuning};

/// A pair needs this many wrong-sound misses to be asked about.
const PAIR_COUNT_MIN: u32 = 2;
/// The most pairs in one check, and how many times each kana is asked.
const MAX_PAIRS: usize = 4;
const ROUNDS: usize = 3;
/// A take that could not be heard is asked once more, then left out.
const MAX_TRIES: u32 = 2;

/// The first line of a voice check.
pub const START_LINE: &str = "Say each one after me.";
/// Said after each take.
pub const GOT_IT: &str = "Got it.";
/// Said when a take could not be heard.
pub const NOT_HEARD: &str = "I didn't catch that.";
/// The offer, in two sentences.
pub const OFFER: [&str; 3] = [
    "I may be mishearing your voice.",
    "Want a ninety-second voice check?",
    "I keep only numbers, never recordings.",
];
/// Said when the check is over and nothing was eased.
pub const CLEAR_LINE: &str = "Your voice sounds clear to me, so I'll keep my usual settings.";
/// Said when the learner turns the offer down.
pub const DECLINED_LINE: &str = "Okay, no voice check.";
/// Said when the learner stops a voice check that runs.
pub const STOPPED_LINE: &str = "Okay, no more voice check.";
/// Said when a check ended and not one take could be heard.
pub const NOTHING_LINE: &str = "I couldn't hear any of that, so nothing changed.";
/// Said when a check ended and no pair had enough takes on both sides.
pub const TOO_FEW_LINE: &str = "I didn't get enough clear takes, so nothing changed.";
/// Said when there is no pair to check.
pub const NOTHING_TO_CHECK: &str = "I have no mixed-up sounds to check yet.";
/// Said after "reset my voice tuning".
pub const RESET_LINE: &str = "Done, I've forgotten your voice tuning.";

/// The whole sentences the voice check says again and again (see [`crate::engine::FIXED_LINES`]).
pub const FIXED_LINES: &[&str] = &[
    START_LINE,
    GOT_IT,
    NOT_HEARD,
    OFFER[0],
    OFFER[1],
    OFFER[2],
    CLEAR_LINE,
    RESET_LINE,
    DECLINED_LINE,
    STOPPED_LINE,
    NOTHING_LINE,
    TOO_FEW_LINE,
    NOTHING_TO_CHECK,
];

/// The pairs to check, as (target, said, count), from `confusions` (target, said, count): both
/// scripts of a pair (が>あ and ガ>ア) are one, counts added and asked in the script counted
/// more. A pair needs [`PAIR_COUNT_MIN`] misses and to pass `eligible`; the most missed
/// [`MAX_PAIRS`] come, ties by kana.
pub fn pick(
    confusions: &[(String, String, u32)],
    eligible: impl Fn(&str, &str) -> bool,
) -> Vec<(String, String, u32)> {
    // (pair key, target, said, total, the largest single count)
    let mut folded: Vec<(String, String, String, u32, u32)> = Vec::new();
    for (target, said, count) in confusions {
        let key = pair_key(target, said);
        match folded.iter_mut().find(|f| f.0 == key) {
            Some(entry) => {
                entry.3 += count;
                if *count > entry.4 {
                    (entry.1, entry.2, entry.4) = (target.clone(), said.clone(), *count);
                }
            }
            None => folded.push((key, target.clone(), said.clone(), *count, *count)),
        }
    }
    folded.retain(|f| f.3 >= PAIR_COUNT_MIN && eligible(&f.1, &f.2));
    folded.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| a.0.cmp(&b.0)));
    folded
        .into_iter()
        .take(MAX_PAIRS)
        .map(|(_, target, said, count, _)| (target, said, count))
        .collect()
}

/// The kana of the takes, in order: [`ROUNDS`] rounds in which each pair gives its target and
/// then its rival, a kana already asked in the round being skipped. Interleaving stops three
/// takes in a row from looking steadier than they are.
pub fn plan(pairs: &[(String, String)]) -> Vec<String> {
    let mut takes = Vec::new();
    for _ in 0..ROUNDS {
        let mut round: Vec<String> = Vec::new();
        for kana in pairs.iter().flat_map(|(target, said)| [target, said]) {
            if !round
                .iter()
                .any(|k| romaji::hiragana(k) == romaji::hiragana(kana))
            {
                round.push(kana.clone());
            }
        }
        takes.extend(round);
    }
    takes
}

/// One number a take left behind: the gain of `rival` over `target`. `own` is true on a take of
/// `target` (it should be low), false on a take of `rival` (it should be high).
#[derive(Debug, Clone, PartialEq)]
struct Reading {
    target: String,
    rival: String,
    own: bool,
    gain: f64,
}

/// Whether two (target, said) pairs are the same pair, whichever script they are written in.
fn same(a: &(String, String), b: &(String, String)) -> bool {
    pair_key(&a.0, &a.1) == pair_key(&b.0, &b.1)
}

/// A voice check that is running.
#[derive(Debug, Clone)]
pub struct VoiceCheck {
    takes: Vec<String>,
    /// The pairs asked about: (target, rival).
    pairs: Vec<(String, String)>,
    at: usize,
    tries: u32,
    results: Vec<Reading>,
    /// The drill that was running when the check began, to carry on with afterwards.
    parked: Option<Drill>,
}

impl VoiceCheck {
    /// A check over `pairs` (at least one).
    pub fn new(pairs: Vec<(String, String)>) -> Option<Self> {
        (!pairs.is_empty()).then(|| Self {
            takes: plan(&pairs),
            pairs,
            at: 0,
            tries: 0,
            results: Vec::new(),
            parked: None,
        })
    }

    /// Keep `drill` (the one that was running) to carry on with afterwards.
    pub fn parking(mut self, drill: Option<Drill>) -> Self {
        self.parked = drill;
        self
    }

    /// The kana being asked for.
    pub fn current(&self) -> &str {
        &self.takes[self.at.min(self.takes.len() - 1)]
    }

    /// The kana to score the current take against, to run the model once: the one asked for
    /// (it decides whether the take was heard), then the target of every pair whose rival is
    /// the one asked for.
    pub fn targets(&self) -> Vec<&str> {
        let asked = romaji::hiragana(self.current());
        std::iter::once(self.current())
            .chain(
                self.pairs
                    .iter()
                    .filter(|(_, rival)| romaji::hiragana(rival) == asked)
                    .map(|(target, _)| target.as_str()),
            )
            .collect()
    }

    /// Where the check is: (take, of how many).
    pub fn place(&self) -> (usize, usize) {
        (self.at.min(self.takes.len() - 1) + 1, self.takes.len())
    }

    /// What to say for the current take: `「あ」.`, with the first line before the first take.
    pub fn prompt(&self) -> String {
        let say = format!("「{}」.", self.current());
        if self.at == 0 && self.tries == 0 {
            format!("{START_LINE} {say}")
        } else {
            say
        }
    }

    /// The card for the current take.
    pub fn card(&self) -> Card {
        let (at, of) = self.place();
        Card {
            title: "Voice check".to_owned(),
            footer: Some(format!("{at} of {of} \u{b7} not graded")),
            hero: vec![Glyph {
                text: self.current().to_owned(),
                caption: Some(romaji::to_romaji(self.current())),
                tone: Tone::Normal,
            }],
            ..Card::default()
        }
    }

    /// Forget what was measured so far (the tuning was reset while the check ran).
    pub fn forget_takes(&mut self) {
        self.results.clear();
    }

    /// The drill to carry on with.
    pub fn take_parked(&mut self) -> Option<Drill> {
        self.parked.take()
    }

    /// Keep the numbers of one take and move on; `checks` are the audio scored against
    /// [`VoiceCheck::targets`]. Every rival of the kana asked for is kept (the audio as an
    /// attempt at it). For a pair whose rival was asked for, the gain of the rival over the pair's
    /// target is kept from the check of that target. Returns whether the check is over.
    pub fn record(&mut self, checks: &[Check]) -> bool {
        let asked = self.current().to_owned();
        // A rival the scorer tried twice (it is listed, and it is what was heard) counts once.
        let rivals = |check: &Check| {
            let mut found: Vec<(String, f64)> = Vec::new();
            for (mora, said, gain) in &check.rivals {
                if *mora == 0 && !found.iter().any(|(s, _)| s == said) {
                    found.push((said.clone(), *gain));
                }
            }
            found
        };
        if let Some(first) = checks.first() {
            for (rival, gain) in rivals(first) {
                self.results.push(Reading {
                    target: asked.clone(),
                    rival,
                    own: true,
                    gain,
                });
            }
        }
        for check in checks.iter().skip(1) {
            let found = rivals(check)
                .into_iter()
                .find(|(rival, _)| romaji::hiragana(rival) == romaji::hiragana(&asked));
            if let Some((rival, gain)) = found {
                self.results.push(Reading {
                    target: check.target.clone(),
                    rival,
                    own: false,
                    gain,
                });
            }
        }
        self.skip()
    }

    /// Leave the current take out and move on. Returns whether the check is over.
    pub fn skip(&mut self) -> bool {
        self.at += 1;
        self.tries = 0;
        self.at >= self.takes.len()
    }

    /// The current take could not be heard. Returns whether it was left out (and the check may
    /// be over, see [`VoiceCheck::skip`]) rather than asked once more.
    pub fn unheard(&mut self) -> Option<bool> {
        self.tries += 1;
        (self.tries >= MAX_TRIES).then(|| self.skip())
    }

    /// The gains of `pair`, on takes of the target (`own`) or on takes of the rival.
    fn gains(&self, pair: &(String, String), own: bool) -> Vec<f64> {
        self.results
            .iter()
            .filter(|r| r.own == own && same(&(r.target.clone(), r.rival.clone()), pair))
            .map(|r| r.gain)
            .collect()
    }

    /// Put what the check measured into `tuning` and say how it went. A pair of the check is
    /// stored when it has [`PAIRED_MIN`] takes on both sides, replacing what was measured of it
    /// before; any other rival of a kana asked, with that many takes of the kana and one of them
    /// above 0, is stored from those takes alone, unless an earlier check measured both its
    /// sides. Everything else stays as it was.
    pub fn finish(&self, tuning: &mut Tuning) -> String {
        // Nothing was heard (or the tuning was reset meanwhile): what an earlier check measured
        // stays, and nothing is said about the voice.
        if self.results.is_empty() {
            return NOTHING_LINE.to_owned();
        }
        let mut stored: Vec<(String, String)> = Vec::new();
        for pair in &self.pairs {
            let (own, side) = (self.gains(pair, true), self.gains(pair, false));
            if own.len() >= PAIRED_MIN && side.len() >= PAIRED_MIN {
                tuning.clear_pair(&pair.0, &pair.1);
                own.iter()
                    .for_each(|g| tuning.add_own(&pair.0, &pair.1, *g));
                side.iter()
                    .for_each(|g| tuning.add_rival_side(&pair.0, &pair.1, *g));
                stored.push(pair.clone());
            }
        }
        let chosen = stored.len();
        for reading in self.results.iter().filter(|r| r.own) {
            let pair = (reading.target.clone(), reading.rival.clone());
            if self.pairs.iter().chain(&stored).any(|p| same(p, &pair))
                || tuning.measured(&pair.0, &pair.1)
            {
                continue;
            }
            let own = self.gains(&pair, true);
            if own.len() >= PAIRED_MIN && own.iter().any(|g| *g > 0.0) {
                tuning.clear_pair(&pair.0, &pair.1);
                own.iter()
                    .for_each(|g| tuning.add_own(&pair.0, &pair.1, *g));
                stored.push(pair);
            }
        }
        tuning.finish_voice_check();
        for pair in &stored[..chosen] {
            tracing::info!(
                pair = %pair_key(&pair.0, &pair.1),
                own = %listed(&self.gains(pair, true)),
                rival_side = %listed(&self.gains(pair, false)),
                extra = tuning.extra(&pair.0, &pair.1, 5.0),
                mixed = tuning.is_mixed(&pair.0, &pair.1),
                "voice check pair"
            );
        }
        summary(tuning, &stored, chosen)
    }
}

/// Gains for the log: `11.0 14.5`.
fn listed(gains: &[f64]) -> String {
    gains
        .iter()
        .map(|g| format!("{g:.1}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `「が」 and 「た」`, the kana of the first two pairs.
fn named(pairs: &[(String, String)]) -> Vec<String> {
    let mut kana: Vec<String> = Vec::new();
    for (target, _) in pairs {
        let quoted = format!("「{target}」");
        if !kana.contains(&quoted) {
            kana.push(quoted);
        }
    }
    kana.truncate(2);
    kana
}

/// What the end of a check says about the pairs it `stored`, the first `paired` of them with
/// both sides: what is eased, and the first pair whose sounds the learner's own takes could not
/// keep apart, with its tip. The voice is only called clear when a pair had both sides.
fn summary(tuning: &Tuning, stored: &[(String, String)], paired: usize) -> String {
    let ours = |p: &(String, String)| stored.iter().any(|s| same(s, p));
    let eased = named(&tuning.eased().into_iter().filter(ours).collect::<Vec<_>>());
    let mixed = tuning.mixed().into_iter().find(ours);
    if eased.is_empty() && mixed.is_none() {
        return if paired == 0 {
            TOO_FEW_LINE.to_owned()
        } else {
            format!("Done. {CLEAR_LINE}")
        };
    }
    let mut line = String::from("Done.");
    if !eased.is_empty() {
        line.push_str(&format!(" I'll go easier on {}.", eased.join(" and ")));
    }
    if let Some((target, said)) = mixed {
        line.push_str(&format!(
            " Your 「{target}」 sometimes sounds like 「{said}」 to me, so we'll work on that."
        ));
        if let Some(tip) = tips::tip(&target, &Fault::Sound(said)) {
            line.push_str(&format!(" Tip: {tip}"));
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::score::ctc::{self, tests::speaking};

    fn check_of(said: &str, target: &str) -> Check {
        ctc::check(&speaking(said), &ctc::to_hiragana(target))
    }

    /// An attempt at `target` heard right, with these rivals (the kana said and its gain).
    fn check_with(target: &str, rivals: &[(&str, f64)]) -> Check {
        let mut check = check_of(target, target);
        check.rivals = rivals
            .iter()
            .map(|(said, gain)| (0, (*said).to_owned(), *gain))
            .collect();
        check
    }

    fn pair(target: &str, said: &str) -> (String, String) {
        (target.to_owned(), said.to_owned())
    }

    fn counted(target: &str, said: &str, n: u32) -> (String, String, u32) {
        (target.to_owned(), said.to_owned(), n)
    }

    /// Run a check on one pair: three rounds of the target and the rival, with these gains of the
    /// rival over the target on takes of the target (`own`) and on takes of the rival (`side`).
    fn run(target: &str, rival: &str, own: &[f64], side: &[f64], tuning: &mut Tuning) -> String {
        let mut check = VoiceCheck::new(vec![pair(target, rival)]).unwrap();
        for (own, side) in own.iter().zip(side) {
            check.record(&[check_with(target, &[(rival, *own)])]);
            check.record(&[
                check_with(rival, &[(target, -1.0)]),
                check_with(target, &[(rival, *side)]),
            ]);
        }
        check.finish(tuning)
    }

    #[test]
    fn pairs_fold_both_scripts_filter_and_come_most_missed_first() {
        let confusions = vec![
            counted("が", "あ", 2),
            counted("ガ", "ア", 3),
            counted("み", "び", 4),
            counted("た", "だ", 4),
            counted("も", "ま", 3),
            counted("す", "し", 2),
            counted("と", "ど", 1),
            counted("ず", "じゅ", 9),
        ];
        let picked = pick(&confusions, |target, _| target != "ず");
        // が and ガ are one pair, asked in the script counted more; ties go by kana; four at most.
        assert_eq!(
            picked,
            [
                counted("ガ", "ア", 5),
                counted("た", "だ", 4),
                counted("み", "び", 4),
                counted("も", "ま", 3),
            ]
        );
        // Under two misses does not count, and nothing eligible is nothing.
        assert!(pick(&confusions[6..7], |_, _| true).is_empty());
        assert!(pick(&confusions, |_, _| false).is_empty());
    }

    #[test]
    fn the_plan_interleaves_each_pair_three_times_and_skips_a_kana_already_asked() {
        let pairs = [
            pair("が", "あ"),
            pair("み", "び"),
            pair("た", "だ"),
            pair("も", "ま"),
        ];
        let takes = plan(&pairs);
        assert_eq!(takes.len(), 24);
        assert_eq!(takes[..8].join(""), "があみびただもま");
        assert_eq!(takes[8..16], takes[..8]);
        // A kana in two pairs (あ), or in two scripts (あ, ア), is asked once a round.
        let shared = plan(&[pair("が", "あ"), pair("ぎ", "あ"), pair("か", "ア")]);
        assert_eq!(shared.len(), 3 * 4);
        assert_eq!(shared[..4].join(""), "があぎか");
        assert!(plan(&[]).is_empty());
    }

    #[test]
    fn the_prompt_names_the_kana_and_the_targets_add_the_pairs_it_is_the_rival_of() {
        let mut check = VoiceCheck::new(vec![pair("み", "び"), pair("ひ", "び")]).unwrap();
        assert_eq!(check.prompt(), "Say each one after me. 「み」.");
        assert_eq!(check.card().title, "Voice check");
        assert_eq!(check.card().hero[0].caption.as_deref(), Some("mi"));
        assert_eq!(check.targets(), ["み"]);
        check.record(&[check_with("み", &[])]);
        assert_eq!(check.prompt(), "「び」.");
        assert_eq!(check.place(), (2, 9));
        // び is the rival of み and of ひ: both are scored on the audio.
        assert_eq!(check.targets(), ["び", "み", "ひ"]);
        assert_eq!(check.unheard(), None);
        assert_eq!(check.unheard(), Some(false), "left out after two tries");
        assert!(VoiceCheck::new(Vec::new()).is_none());
    }

    #[test]
    fn a_take_files_the_rivals_of_the_kana_asked_and_the_rival_gain_of_its_pairs() {
        let mut check = VoiceCheck::new(vec![pair("み", "び")]).unwrap();
        // A take of み: every rival of it, as a take of the target.
        check.record(&[check_with("み", &[("び", 8.0), ("ぎ", 3.0)])]);
        // A take of び: its own rivals, and how far び sat from み.
        check.record(&[
            check_with("び", &[("み", -20.0)]),
            check_with("み", &[("び", 30.0), ("ぎ", 4.0)]),
        ]);
        let found: Vec<(&str, &str, bool, f64)> = check
            .results
            .iter()
            .map(|r| (r.target.as_str(), r.rival.as_str(), r.own, r.gain))
            .collect();
        assert_eq!(
            found,
            [
                ("み", "び", true, 8.0),
                ("み", "ぎ", true, 3.0),
                ("び", "み", true, -20.0),
                ("み", "び", false, 30.0),
            ]
        );
    }

    #[test]
    fn a_take_heard_as_the_rival_counts_once() {
        // The scorer tries び against み twice here: as a listed rival and as the sound it heard.
        let heard_as_rival = check_of("び", "み");
        let tried = heard_as_rival.rivals.iter().filter(|r| r.1 == "び").count();
        assert_eq!(tried, 2, "{:?}", heard_as_rival.rivals);
        let mut check = VoiceCheck::new(vec![pair("み", "び")]).unwrap();
        check.record(&[heard_as_rival]);
        assert_eq!(check.gains(&pair("み", "び"), true).len(), 1);
    }

    /// A voice that says み close to び (gains 12-17) but says び clearly (30-38): the threshold sits
    /// between them, above the old cap.
    #[test]
    fn a_pair_with_clearly_apart_sounds_is_eased_and_a_new_check_replaces_it() {
        let mut tuning = Tuning::default();
        let line = run(
            "み",
            "び",
            &[12.0, 14.0, 17.0],
            &[30.0, 33.0, 38.0],
            &mut tuning,
        );
        assert_eq!(line, "Done. I'll go easier on 「み」.");
        assert!((tuning.extra("み", "び", 5.0) - 18.5).abs() < 1e-9);
        // The rival's own takes (び against み, all below 0) are not stored.
        assert_eq!(tuning.extra("び", "み", 5.0), 0.0);
        // Run again with a clear voice: what was measured of the pair is replaced.
        let line = run("み", "び", &[0.0; 3], &[20.0; 3], &mut tuning);
        assert!((tuning.extra("み", "び", 5.0) - 5.0).abs() < 1e-9);
        assert!(line.starts_with("Done."), "{line}");
    }

    #[test]
    fn the_four_end_lines() {
        let mut tuning = Tuning::default();
        // Nothing to ease and nothing mixed.
        let clear = run("み", "び", &[0.0; 3], &[3.0, 4.0, 5.0], &mut tuning);
        assert_eq!(clear, format!("Done. {CLEAR_LINE}"));
        // The pair stays measured, so the check is not offered for it again.
        assert!(tuning.measured("み", "び") && tuning.eased().is_empty());
        // Mixed: the learner's careful と is as close to ど as their ど, and a tip comes.
        let mixed = run(
            "と",
            "ど",
            &[25.0, 26.0, 27.0],
            &[30.0, 32.0, 34.0],
            &mut tuning,
        );
        assert_eq!(
            mixed,
            "Done. Your 「と」 sometimes sounds like 「ど」 to me, so we'll work on that. \
             Tip: It's a soft sound: your throat stays quiet."
        );
        assert_eq!(tuning.mixed(), [pair("と", "ど")]);
        // Eased and mixed in one check say both.
        let mut check = VoiceCheck::new(vec![pair("み", "び"), pair("と", "ど")]).unwrap();
        for round in 0..3 {
            let g = |base: f64| base + f64::from(round);
            check.record(&[check_with("み", &[("び", g(12.0))])]);
            check.record(&[check_with("び", &[]), check_with("み", &[("び", g(30.0))])]);
            check.record(&[check_with("と", &[("ど", g(25.0))])]);
            check.record(&[check_with("ど", &[]), check_with("と", &[("ど", g(30.0))])]);
        }
        let both = check.finish(&mut Tuning::default());
        assert!(
            both.starts_with("Done. I'll go easier on 「み」. Your 「と」 sometimes sounds like"),
            "{both}"
        );
        // Too few takes on a side: nothing changed, and it says so.
        let mut few = VoiceCheck::new(vec![pair("み", "び")]).unwrap();
        few.record(&[check_with("み", &[("び", 5.0)])]);
        few.record(&[check_with("び", &[]), check_with("み", &[("び", 30.0)])]);
        let mut before = Tuning::default();
        assert_eq!(few.finish(&mut before), TOO_FEW_LINE);
        assert!(before.is_empty());
        // Another rival that came close on three takes does not make the voice "clear": the pair
        // asked about still has no rival side.
        let mut one_side = VoiceCheck::new(vec![pair("み", "び")]).unwrap();
        for _ in 0..3 {
            one_side.record(&[check_with("み", &[("び", 5.0), ("ぎ", 2.0)])]);
            one_side.skip();
        }
        assert_eq!(one_side.finish(&mut before), TOO_FEW_LINE);
        assert!(before.is_empty());
    }

    #[test]
    fn a_check_replaces_only_the_pairs_it_measured_and_leaves_partial_ones_alone() {
        let mut tuning = Tuning::default();
        for g in [14.0, 15.0, 16.0] {
            tuning.add_own("た", "だ", g);
        }
        for g in [30.0, 31.0, 32.0] {
            tuning.add_rival_side("た", "だ", g);
        }
        let before_ta = tuning.eased();
        assert_eq!(before_ta, [pair("た", "だ")]);
        let mut check = VoiceCheck::new(vec![pair("み", "び"), pair("た", "だ")]).unwrap();
        // た>だ gets one take on each side only: it stays as it was.
        for (round, g) in [12.0, 14.0, 17.0].into_iter().enumerate() {
            check.record(&[check_with("み", &[("び", g)])]);
            check.record(&[check_with("び", &[]), check_with("み", &[("び", g + 20.0)])]);
            if round == 0 {
                check.record(&[check_with("た", &[("だ", 0.0)])]);
                check.record(&[check_with("だ", &[]), check_with("た", &[("だ", 40.0)])]);
            } else {
                check.skip();
                check.skip();
            }
        }
        let line = check.finish(&mut tuning);
        assert!(line.starts_with("Done. I'll go easier on 「み」"), "{line}");
        assert_eq!(tuning.eased(), [pair("み", "び"), pair("た", "だ")]);
    }

    #[test]
    fn another_rival_of_a_kana_asked_is_stored_from_its_own_takes_alone() {
        let mut tuning = Tuning::default();
        let mut check = VoiceCheck::new(vec![pair("み", "び")]).unwrap();
        for g in [12.0, 14.0, 17.0] {
            check.record(&[check_with("み", &[("び", g), ("ぎ", 9.0)])]);
            check.record(&[check_with("び", &[]), check_with("み", &[("び", g + 20.0)])]);
        }
        check.finish(&mut tuning);
        // み>ぎ: three own takes, no rival side: the old rule, capped at 5.
        assert_eq!(tuning.extra("み", "ぎ", 5.0), 5.0);
        // A later check on another pair of み hears び close again: what the first check measured
        // of み>び on both sides is not replaced by those takes alone.
        let before = tuning.extra("み", "び", 5.0);
        let mut check = VoiceCheck::new(vec![pair("み", "に")]).unwrap();
        for g in [12.0, 14.0, 17.0] {
            check.record(&[check_with("み", &[("に", 0.0), ("び", g)])]);
            check.record(&[check_with("に", &[]), check_with("み", &[("に", 30.0)])]);
        }
        check.finish(&mut tuning);
        assert!(tuning.measured("み", "び"));
        assert_eq!(tuning.extra("み", "び", 5.0), before);
    }

    #[test]
    fn a_check_with_no_usable_take_keeps_what_was_measured_before() {
        let mut tuning = Tuning::default();
        for g in [14.0, 15.0, 16.0] {
            tuning.add_own("が", "あ", g);
        }
        tuning.add_rival_side("が", "あ", 30.0);
        tuning.add_rival_side("が", "あ", 31.0);
        let before = tuning.clone();
        let mut check = VoiceCheck::new(vec![pair("が", "あ")]).unwrap();
        for _ in 0..5 {
            assert!(!check.skip());
        }
        assert!(check.skip());
        assert_eq!(check.finish(&mut tuning), NOTHING_LINE);
        assert_eq!(tuning, before);
        // Takes forgotten (the tuning was reset meanwhile) are the same.
        let mut check = VoiceCheck::new(vec![pair("が", "あ")]).unwrap();
        check.record(&[check_with("が", &[("あ", 5.0)])]);
        check.forget_takes();
        assert_eq!(check.finish(&mut tuning), NOTHING_LINE);
        assert_eq!(tuning, before);
    }

    #[test]
    fn the_fixed_lines_include_the_new_ones() {
        for line in [TOO_FEW_LINE, NOTHING_TO_CHECK, OFFER[1]] {
            assert!(FIXED_LINES.contains(&line), "{line}");
        }
        assert!(OFFER[1].contains("ninety-second"));
    }
}
