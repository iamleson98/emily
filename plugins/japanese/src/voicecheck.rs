//! The opt-in voice check: about a minute of single kana said after Emily, nothing graded, to
//! measure how this learner's voice sits against the scorer's rivals (see [`crate::score::tune`]).
//!
//! The takes are the five vowels twice (they guard the pairs that end in a vowel, like が and
//! あ), then the four started kana that were missed most, three times each: 22 takes, about a
//! minute. A kana in both scripts (が and ガ) is one. Only numbers are
//! kept: for each take, the gain of every rival over the kana asked for. The audio is scored
//! where it is heard and dropped; nothing of it reaches the disk or even this struct.

use emily_plugin::{Card, Glyph, Tone};

use crate::engine::Drill;
use crate::romaji;
use crate::score::{Check, Tuning};

/// The kana of the first takes.
const VOWELS: &str = "あいうえお";
/// How many times each vowel is said.
const VOWEL_TAKES: usize = 2;
/// How many missed kana come next, and how many times each is said.
const MISSED_KANA: usize = 4;
const MISSED_TAKES: usize = 3;
/// The margin a take must stay under to count as said right.
const PASS_MARGIN: f64 = 5.0;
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
    "Want a one-minute voice check?",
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
];

/// The kana of the takes, in order: the vowels, then `missed` (kana with their miss counts,
/// started, one mora each) most missed first.
pub fn plan(missed: &[(String, u32)]) -> Vec<String> {
    let mut takes = Vec::new();
    for _ in 0..VOWEL_TAKES {
        takes.extend(VOWELS.chars().map(String::from));
    }
    // One entry per sound: が and ガ add their misses and are asked as the one missed more.
    let mut ranked: Vec<(String, String, u32, u32)> = Vec::new();
    for (kana, count) in missed {
        let sound = romaji::hiragana(kana);
        if VOWELS.contains(&sound) {
            continue;
        }
        match ranked.iter_mut().find(|r| r.1 == sound) {
            Some(entry) => {
                entry.2 += count;
                if *count > entry.3 {
                    entry.0 = kana.clone();
                    entry.3 = *count;
                }
            }
            None => ranked.push((kana.clone(), sound, *count, *count)),
        }
    }
    ranked.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.1.cmp(&b.1)));
    for (kana, ..) in ranked.into_iter().take(MISSED_KANA) {
        takes.extend(std::iter::repeat_n(kana, MISSED_TAKES));
    }
    takes
}

/// What one take left behind: numbers and the kana asked for.
#[derive(Debug, Clone, PartialEq)]
struct Take {
    kana: String,
    passed: bool,
    /// Each rival of the kana, with its gain over it.
    rivals: Vec<(String, f64)>,
}

/// A voice check that is running.
#[derive(Debug, Clone)]
pub struct VoiceCheck {
    takes: Vec<String>,
    at: usize,
    tries: u32,
    results: Vec<Take>,
    /// The drill that was running when the check began, to carry on with afterwards.
    parked: Option<Drill>,
}

impl VoiceCheck {
    /// A check over `takes` (at least one), keeping `parked` for afterwards.
    pub fn new(takes: Vec<String>, parked: Option<Drill>) -> Option<Self> {
        (!takes.is_empty()).then_some(Self {
            takes,
            at: 0,
            tries: 0,
            results: Vec::new(),
            parked,
        })
    }

    /// The kana being asked for.
    pub fn current(&self) -> &str {
        &self.takes[self.at.min(self.takes.len() - 1)]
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

    /// Keep the numbers of one take and move on. Returns whether the check is over.
    pub fn record(&mut self, check: &Check) -> bool {
        self.results.push(Take {
            kana: self.current().to_owned(),
            passed: check.passed(PASS_MARGIN),
            rivals: check
                .rivals
                .iter()
                .filter(|(mora, _, _)| *mora == 0)
                .map(|(_, said, gain)| (said.clone(), *gain))
                .collect(),
        });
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

    /// Put what the check measured into `tuning` (replacing what an earlier check measured) and
    /// say how it went.
    pub fn finish(&self, tuning: &mut Tuning) -> String {
        // Nothing was heard (or the tuning was reset meanwhile): what an earlier check measured
        // stays, and nothing is said about the voice.
        if self.results.is_empty() {
            return NOTHING_LINE.to_owned();
        }
        tuning.clear_voice_check();
        let mut targets: Vec<&str> = Vec::new();
        for take in &self.results {
            if !targets.contains(&take.kana.as_str()) {
                targets.push(&take.kana);
            }
        }
        for target in targets {
            let takes: Vec<&Take> = self.results.iter().filter(|t| t.kana == target).collect();
            // The rivals that came close on any take of the target: all their gains count.
            let mut rivals: Vec<&str> = Vec::new();
            for take in &takes {
                for (said, gain) in &take.rivals {
                    if *gain > 0.0 && !rivals.contains(&said.as_str()) {
                        rivals.push(said);
                    }
                }
            }
            for said in rivals {
                for take in &takes {
                    let gain = take
                        .rivals
                        .iter()
                        .find(|(s, _)| s == said)
                        .map_or(0.0, |(_, g)| *g);
                    tuning.add_own(target, said, gain);
                }
            }
            // The kana was asked for and said right: each rival would have been this much
            // better than it, which the rival's own pair must stay below.
            for take in takes.iter().filter(|t| t.passed) {
                for (said, gain) in &take.rivals {
                    tuning.add_rival_side(said, target, -gain);
                }
            }
        }
        tuning.finish_voice_check();
        summary(tuning)
    }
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

/// What the end of a check says.
fn summary(tuning: &Tuning) -> String {
    let mut line = String::from("Done.");
    let eased = named(&tuning.eased());
    if eased.is_empty() {
        line.push(' ');
        line.push_str(CLEAR_LINE);
    } else {
        line.push_str(&format!(" I'll go easier on {}.", eased.join(" and ")));
    }
    if let Some((target, said)) = tuning.unresolved().first() {
        line.push_str(&format!(
            " I still can't tell your 「{target}」 from 「{said}」, so we'll practise that."
        ));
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

    #[test]
    fn the_plan_is_the_vowels_twice_then_the_most_missed_kana_three_times() {
        let missed: Vec<(String, u32)> = ["か", "が", "た", "ず", "ふ", "ぬ", "ね", "の", "あ"]
            .iter()
            .enumerate()
            .map(|(i, k)| ((*k).to_owned(), 9 - i as u32))
            .collect();
        let takes = plan(&missed);
        assert_eq!(takes.len(), 10 + 4 * 3);
        assert_eq!(takes[..5].join(""), "あいうえお");
        assert_eq!(takes[5..10].join(""), "あいうえお");
        assert_eq!(&takes[10..13], ["か", "か", "か"]);
        // The vowel is not asked again among the missed ones, and only four kana come.
        assert!(!takes[10..].contains(&"あ".to_owned()));
        assert_eq!(
            takes.last().map(String::as_str),
            Some("ず"),
            "ふ is the fifth"
        );
        assert_eq!(plan(&[]).len(), 10);
        // Katakana count as the kana they are read as, and が and ガ are one kana.
        assert_eq!(plan(&[("ア".to_owned(), 3)]).len(), 10);
        let both = plan(&[
            ("が".to_owned(), 1),
            ("ガ".to_owned(), 3),
            ("た".to_owned(), 2),
        ]);
        assert_eq!(&both[10..], ["ガ", "ガ", "ガ", "た", "た", "た"]);
    }

    #[test]
    fn a_take_keeps_numbers_and_moves_on_and_the_prompt_names_the_kana() {
        let mut check = VoiceCheck::new(vec!["あ".into(), "が".into()], None).unwrap();
        assert_eq!(check.prompt(), "Say each one after me. 「あ」.");
        assert_eq!(check.card().title, "Voice check");
        assert_eq!(check.card().hero[0].caption.as_deref(), Some("a"));
        assert!(!check.record(&check_of("あ", "あ")));
        assert_eq!(check.prompt(), "「が」.");
        assert_eq!(check.place(), (2, 2));
        assert_eq!(check.unheard(), None);
        assert_eq!(check.unheard(), Some(true), "left out after two tries");
        assert!(VoiceCheck::new(Vec::new(), None).is_none());
    }

    /// A voice that says が as a bare あ a little (gains near 11-16) but says あ itself clearly.
    #[test]
    fn a_check_eases_a_pair_and_guards_it_with_the_vowel_takes() {
        let mut check = VoiceCheck::new(
            ["あ", "あ", "が", "が", "が"]
                .iter()
                .map(|k| (*k).to_owned())
                .collect(),
            None,
        )
        .unwrap();
        let mut take = |target: &str, rival_gain: f64| {
            let mut c = check_of(target, target);
            c.rivals = vec![
                (
                    0,
                    if target == "が" { "あ" } else { "が" }.to_owned(),
                    rival_gain,
                ),
                (0, "ざ".to_owned(), -8.0),
            ];
            check.record(&c)
        };
        take("あ", -30.0);
        take("あ", -28.0);
        take("が", 11.0);
        take("が", 14.0);
        assert!(take("が", 16.0));
        let mut tuning = Tuning::default();
        let line = check.finish(&mut tuning);
        // Said あ clearly: が would have been 28 worse, so が>あ may be eased up to 28-8 = 20,
        // capped at 10 for a same-vowel rival; own p75 = 16: 16+1-5 = 12 -> 10.
        assert!(tuning.extra("が", "あ", 5.0) > 0.0, "{tuning:?}");
        assert!(
            line.starts_with("Done. I'll go easier on 「が」."),
            "{line}"
        );
        assert_eq!(tuning.extra("が", "ざ", 5.0), 0.0);
        // Run again with a clear voice: what was measured is replaced.
        let mut clear = VoiceCheck::new(vec!["が".into(); 3], None).unwrap();
        for _ in 0..3 {
            clear.record(&check_of("が", "が"));
        }
        let line = clear.finish(&mut tuning);
        assert_eq!(tuning.extra("が", "あ", 5.0), 0.0);
        assert!(line.contains(CLEAR_LINE), "{line}");
    }

    #[test]
    fn a_rival_too_close_to_ease_is_named_as_unresolved() {
        let mut check = VoiceCheck::new(
            ["ず", "ず", "ず", "じゅ", "じゅ", "じゅ"]
                .iter()
                .map(|k| (*k).to_owned())
                .collect(),
            None,
        )
        .unwrap();
        for _ in 0..3 {
            let mut c = check_of("ず", "ず");
            c.rivals = vec![(0, "じゅ".to_owned(), 12.0)];
            check.record(&c);
        }
        for _ in 0..3 {
            let mut c = check_of("じゅ", "じゅ");
            // Said じゅ, but ず was just 6 worse: the two cannot be told apart safely.
            c.rivals = vec![(0, "ず".to_owned(), -6.0)];
            check.record(&c);
        }
        let mut tuning = Tuning::default();
        let line = check.finish(&mut tuning);
        assert!(
            line.contains("I still can't tell your 「ず」 from 「じゅ」, so we'll practise that."),
            "{line}"
        );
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
        let mut check = VoiceCheck::new(vec!["あ".into(), "い".into()], None).unwrap();
        assert!(!check.skip());
        assert!(check.skip());
        assert_eq!(check.finish(&mut tuning), NOTHING_LINE);
        assert_eq!(tuning, before);
        // Takes forgotten (the tuning was reset meanwhile) are the same.
        let mut check = VoiceCheck::new(vec!["あ".into()], None).unwrap();
        check.record(&check_of("あ", "あ"));
        check.forget_takes();
        assert_eq!(check.finish(&mut tuning), NOTHING_LINE);
        assert_eq!(tuning, before);
    }
}
