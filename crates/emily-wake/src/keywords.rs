//! Turning a wake phrase into sherpa-onnx keyword lines, and mapping the user-facing
//! `wake_sensitivity` onto the spotter's tuning knobs.
//!
//! A keyword line looks like
//! `▁HE Y ▁EM I LY :1.80 #0.20 @hey_emily`:
//! the phrase's pieces from `tokens.txt`, then `:boost` (log-score bonus per matched piece),
//! `#threshold` (minimum average piece probability to fire) and `@label`. sherpa splits lines on
//! whitespace, so the label cannot contain spaces; every variant of one phrase shares the same
//! label, which is what the spotter reports when any of them fires.

use crate::tokens::{TokenTable, WORD_START};

/// At most this many lines are generated for one phrase (each extra line adds a little CPU
/// and a little false-wake risk).
pub const MAX_LINES: usize = 8;
/// Lines generated for each stop phrase (primary reading plus the first spelling variants).
const STOP_LINES_PER_PHRASE: usize = 4;
/// Alternative segmentations tried (beyond the greedy one) for each word of the primary spelling.
const ALT_SEGMENTATIONS: usize = 2;

/// Entries of [`NEIGHBOURS`] that are greetings.
const GREETINGS: &[&str] = &["hey", "hay", "hi"];

/// Phonetic neighbours: other words a speaker may say, or the model may hear, for a word of the
/// wake phrase (lowercase). Seeded for "hey emily" (the default). Extend this table when tuning another
/// phrase. "a" (as in "a emily") was tried as a greeting and removed: it lowered recall (it
/// competes with the right line) and is the likeliest to match ordinary speech.
///
/// For "emily" the model hears the name as "▁E M IL Y" for nearly every voice, so the only
/// respelling is the French spelling ("emilie", "▁E M IL I E"), which TTS voices and some accents
/// produce. Respellings are kept few on purpose: every extra line competes with the right one
/// and widens the set of words that can fire (see [`PHRASE_EXTRAS`] for the ones rejected).
const NEIGHBOURS: &[(&str, &[&str])] = &[
    ("hey", &["hay", "hi"]),
    ("hay", &["hey", "hi"]),
    ("hi", &["hey", "hay"]),
    ("emily", &["emilie"]),
];

/// Whole-phrase respellings, for phrases whose first word the model often hears as something
/// else. Measured on the 29 English `say` voices (`examples/voice_survey.rs`): the model hears
/// the unvoiced "hey" of "Hey Emily" as "pay" ("▁PA Y ▁E M IL Y") for about a third of them, and
/// adding that one line raised the voices detected from 15 to 21 of 29. "he emily" ("▁HE ▁E M IL Y") raised it to 24 but was dropped: it
/// fired on "I am feeling emotionally drained" ("I A M A FEEL"). "emely" (▁E ME LY) was dropped
/// too: it added no voice and fired on "Hey Amelia" (▁A ME LI A) for five voices. "amily" is
/// never a line: it is one sound from "family". "pay emily" itself is ordinary speech only
/// for someone called Emily.
const PHRASE_EXTRAS: &[(&str, &[&str])] = &[("hey emily", &["pay emily"])];

/// Every spelling of the assistant's name that the keyword lines for `phrase` cover: the name
/// (the last word of the phrase) and its [`NEIGHBOURS`] respellings, lowercase. This is what the
/// spotter can fire on, and so what a transcript of the assistant's own speech may contain when
/// it says its name. Callers use it to guard against the assistant waking itself up when it says
/// its own name.
pub fn name_variants(phrase: &str) -> Vec<String> {
    let name = name_of(phrase);
    let mut out = Vec::new();
    if name.is_empty() {
        return out;
    }
    if let Some((_, alts)) = NEIGHBOURS.iter().find(|(k, _)| *k == name) {
        out.extend(alts.iter().map(|a| (*a).to_owned()));
    }
    out.insert(0, name);
    out
}

/// The name part of a wake phrase: its last word (lowercase), e.g. `emily` for `hey emily`.
fn name_of(phrase: &str) -> String {
    phrase
        .split(|c: char| !(c.is_alphanumeric() || c == '\''))
        .rfind(|w| !w.is_empty())
        .map(str::to_lowercase)
        .unwrap_or_default()
}

/// The phrases that mean "stop talking" for the wake phrase `phrase`: `"<name> stop"`,
/// `"stop <name>"` and `"<phrase> stop"` (`emily stop`, `stop emily`, `hey emily stop`).
pub fn stop_phrases(phrase: &str) -> Vec<String> {
    let name = name_of(phrase);
    if name.is_empty() {
        return Vec::new();
    }
    let mut out = vec![format!("{name} stop"), format!("stop {name}")];
    let full = format!("{} stop", phrase.trim());
    if !out.contains(&full.to_lowercase()) {
        out.push(full);
    }
    out
}

/// The sherpa `@label` of the stop keywords for `phrase`: `<name>_stop` (`emily_stop`).
pub fn stop_label_for(phrase: &str) -> String {
    format!("{}_stop", name_of(phrase))
}

/// Spotter tuning derived from `wake_sensitivity`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tuning {
    /// Per-piece log-score bonus (`:` field). Higher makes the phrase easier to match.
    pub boost: f32,
    /// Minimum mean piece probability (`#` field). Lower fires more easily.
    pub threshold: f32,
}

/// Boost at sensitivity 0 and 1 (linear).
const BOOST_RANGE: (f32, f32) = (1.25, 3.25);
/// Threshold at sensitivity 0 and 1 (geometric: equal steps of sensitivity scale the threshold by
/// a constant factor, which suits a probability).
const THRESHOLD_RANGE: (f32, f32) = (0.40, 0.02);

impl Tuning {
    /// Map sensitivity (clamped to `0..=1`; NaN counts as the default 0.5) onto the spotter's
    /// two knobs:
    ///
    /// * `boost` rises linearly from 1.25 to 3.25. It adds a log-score bonus per matched piece
    ///   and decides the borderline voices.
    /// * `threshold` falls geometrically from 0.40 to 0.02. It is the minimum *mean piece
    ///   probability* of the match, the knob that trades misses for false wakes.
    ///
    /// | sensitivity | boost | threshold |
    /// |---|---|---|
    /// | 0.0 | 1.25 | 0.400 |
    /// | 0.5 (default) | 2.25 | 0.089 |
    /// | 1.0 | 3.25 | 0.020 |
    ///
    /// Measured on synthesized speech (the 29 English `say` voices that are not novelty
    /// voices, see `examples/voice_survey.rs`), the default detects "Hey Emily" for 21 of the 29
    /// voices and fired on none of the
    /// ordinary negative sentences. It does fire on the near-homophones "Hey Emil" and "Hey
    /// Amelia" and on "<word> Emily" (see [`PHRASE_EXTRAS`]): a 3.3 M model cannot tell them
    /// apart. Real rooms (TV, music, noise) are harsher than TTS, so the default stays in the
    /// middle: lower `wake_sensitivity` if it wakes by itself.
    pub fn from_sensitivity(sensitivity: f32) -> Self {
        let s = if sensitivity.is_nan() {
            0.5
        } else {
            sensitivity.clamp(0.0, 1.0)
        };
        let boost = BOOST_RANGE.0 + (BOOST_RANGE.1 - BOOST_RANGE.0) * s;
        let threshold = THRESHOLD_RANGE.0 * (THRESHOLD_RANGE.1 / THRESHOLD_RANGE.0).powf(s);
        Self { boost, threshold }
    }
}

/// Split a phrase into words in the vocabulary's case: letters, digits and apostrophes survive;
/// everything else separates words.
fn normalize(phrase: &str, tokens: &TokenTable) -> Vec<String> {
    phrase
        .split(|c: char| !(c.is_alphanumeric() || c == '\''))
        .filter(|w| !w.is_empty())
        .map(|w| tokens.adapt_case(w))
        .collect()
}

/// The sherpa `@label` for a phrase: normalized lowercase words joined by `_`.
pub fn label_for(phrase: &str) -> String {
    phrase
        .split(|c: char| !(c.is_alphanumeric() || c == '\''))
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join("_")
}

/// Alternative spellings of `words` from [`NEIGHBOURS`], excluding the original: the original
/// with exactly one word substituted. Later words come first (the name is the part that is
/// hardest to hear), then the table's order within a word.
///
/// Full cross-products are deliberately not generated: the keyword decoder only ever fires the
/// single best hypothesis, so every extra line is competition for the line that should win
/// (measured: 3 well-chosen lines recalled more than 24).
fn spelling_variants(words: &[String]) -> Vec<Vec<String>> {
    let lower: Vec<String> = words.iter().map(|w| w.to_lowercase()).collect();
    let mut variants = Vec::new();
    // Number of variants that respell the last word (the name); they come first.
    let mut name_variants = 0;
    for (n, i) in (0..lower.len()).rev().enumerate() {
        // Greeting swaps only make sense in front of a name, not for a one-word phrase.
        let swappable = lower.len() > 1 || !GREETINGS.contains(&lower[i].as_str());
        if let Some((_, alts)) = NEIGHBOURS.iter().find(|(k, _)| *k == lower[i] && swappable) {
            for alt in *alts {
                let mut v = lower.clone();
                v[i] = (*alt).to_owned();
                variants.push(v);
            }
        }
        if n == 0 {
            name_variants = variants.len();
        }
    }
    // Whole-phrase respellings go after the name's and before the greeting swaps.
    if let Some((_, extras)) = PHRASE_EXTRAS.iter().find(|(k, _)| *k == lower.join(" ")) {
        for (i, extra) in extras.iter().enumerate() {
            let words = extra.split(' ').map(str::to_owned).collect();
            variants.insert(name_variants + i, words);
        }
    }
    variants
}

/// Keyword lines for sherpa's keywords file, built from `phrase` and the model's `tokens`.
///
/// The first line is the primary reading (greedy longest-match segmentation of the phrase as
/// typed). Further lines, all with the same `@label`, cover other readings so the phrase still
/// fires when it is said differently or the model hears it differently:
///
/// 1. alternative *spellings* from [`NEIGHBOURS`] ("hey"/"hay"/"hi", "emily"/"emilie") and
///    [`PHRASE_EXTRAS`] ("pay emily"), one word substituted at a time, each segmented greedily;
/// 2. alternative *segmentations* of the primary spelling (one word at a time), because the
///    greedy split is only an approximation of the sentencepiece one the model was trained
///    with. Last, because they rarely help and compete with the lines above (see
///    [`MAX_LINES`]).
///
/// At most [`MAX_LINES`] lines are returned. `sensitivity` (`0..=1`) is mapped by
/// [`Tuning::from_sensitivity`] to the per-line `:boost` and `#threshold`.
///
/// Returns an empty vector if the phrase has no words or contains something the vocabulary
/// cannot spell; callers should treat that as an error.
pub fn keyword_lines(phrase: &str, tokens: &TokenTable, sensitivity: f32) -> Vec<String> {
    labelled_lines(
        phrase,
        tokens,
        Tuning::from_sensitivity(sensitivity),
        &label_for(phrase),
        MAX_LINES,
    )
}

/// [`keyword_lines`] with an explicit `label` and line cap.
fn labelled_lines(
    phrase: &str,
    tokens: &TokenTable,
    tuning: Tuning,
    label: &str,
    max_lines: usize,
) -> Vec<String> {
    let words = normalize(phrase, tokens);
    if words.is_empty() {
        return Vec::new();
    }

    let greedy = |ws: &[String]| -> Option<Vec<String>> {
        let mut pieces = Vec::new();
        for w in ws {
            pieces.extend(tokens.segment_word(w)?);
        }
        Some(pieces)
    };
    let Some(primary) = greedy(&words) else {
        return Vec::new();
    };

    let mut segmentations: Vec<Vec<String>> = vec![primary];
    let mut add = |s: Option<Vec<String>>| {
        if let Some(s) = s
            && !segmentations.contains(&s)
        {
            segmentations.push(s);
        }
    };
    for v in spelling_variants(&words) {
        let v: Vec<String> = v.iter().map(|w| tokens.adapt_case(w)).collect();
        add(greedy(&v));
    }
    // Alternative segmentations of the primary spelling: change one word at a time.
    for (i, word) in words.iter().enumerate() {
        let Some(base) = tokens.segment_word(word) else {
            continue;
        };
        // Only splits no longer than the greedy one: more fragments means a less natural
        // reading ("▁ H E Y") and mostly adds false-wake risk.
        for alt in tokens
            .segmentations(word, ALT_SEGMENTATIONS + 1)
            .into_iter()
            .filter(|a| *a != base && a.len() <= base.len())
            .take(ALT_SEGMENTATIONS)
        {
            let mut pieces = Vec::new();
            let mut ok = true;
            for (j, w) in words.iter().enumerate() {
                if j == i {
                    pieces.extend(alt.iter().cloned());
                } else if let Some(p) = tokens.segment_word(w) {
                    pieces.extend(p);
                } else {
                    ok = false;
                    break;
                }
            }
            if ok {
                add(Some(pieces));
            }
        }
    }

    segmentations
        .into_iter()
        .take(max_lines)
        .map(|pieces| {
            format!(
                "{} :{:.2} #{:.2} @{label}",
                pieces.join(" "),
                tuning.boost,
                tuning.threshold
            )
        })
        .collect()
}

/// Keyword lines for the stop phrases of `phrase` (see [`stop_phrases`]), labelled
/// [`stop_label_for`]. Each phrase gets its primary reading plus the first spelling variants;
/// duplicates across phrases are dropped.
pub fn stop_keyword_lines(phrase: &str, tokens: &TokenTable, sensitivity: f32) -> Vec<String> {
    let tuning = Tuning::from_sensitivity(sensitivity);
    let label = stop_label_for(phrase);
    let mut out: Vec<String> = Vec::new();
    if stop_phrases(phrase).is_empty() {
        return out;
    }
    for p in stop_phrases(phrase) {
        for line in labelled_lines(&p, tokens, tuning, &label, STOP_LINES_PER_PHRASE) {
            if !out.contains(&line) {
                out.push(line);
            }
        }
    }
    // A bare "stop" (only acted on while Emily speaks). One short word is easy to match by
    // accident, so it is tuned well below the phrases.
    let strict = Tuning::from_sensitivity(sensitivity.clamp(0.0, 1.0) * BARE_STOP_SENSITIVITY);
    for line in labelled_lines(BARE_STOP, tokens, strict, &label, BARE_STOP_LINES) {
        if !out.contains(&line) {
            out.push(line);
        }
    }
    out
}

/// The single word that stops Emily while she speaks.
pub const BARE_STOP: &str = "stop";
/// Spelling variants of [`BARE_STOP`] that are listened for.
const BARE_STOP_LINES: usize = 2;
/// [`BARE_STOP`] uses this fraction of the configured sensitivity (0.5 becomes 0.25: a
/// threshold of about 0.19 instead of 0.09).
const BARE_STOP_SENSITIVITY: f32 = 0.5;

/// Turn user-supplied extra keywords into wake lines (label [`label_for`]`(phrase)`, tuning from
/// `sensitivity`). Each entry is either a pre-tokenized line as returned by
/// [`crate::calibrate`] (`▁HEY ▁EM I LY`, optional `:boost #threshold` fields are ignored and
/// replaced) or plain words, which are tokenized like the phrase itself. Entries that cannot be
/// expressed with the vocabulary are skipped (with a warning); duplicates of each other or of
/// `existing` lines are dropped.
///
/// Lines learned by `emily wake calibrate` carry the label of the phrase they were learned for
/// (`@hey_emily`). One tagged for another phrase is ignored, and so is an untagged one (saved by
/// an older version) whose letters are not close to `phrase`: after the wake phrase is changed,
/// keywords learned for the old phrase would otherwise fire on the wrong words. A warning says to
/// train again.
pub fn extra_keyword_lines(
    extra: &[String],
    phrase: &str,
    tokens: &TokenTable,
    sensitivity: f32,
    existing: &[String],
) -> Vec<String> {
    let tuning = Tuning::from_sensitivity(sensitivity);
    let label = label_for(phrase);
    let body_of = |l: &str| l.split(" :").next().unwrap_or(l).trim().to_owned();
    let mut seen: Vec<String> = existing.iter().map(|l| body_of(l)).collect();
    let mut out = Vec::new();
    let mut other_phrase = 0usize;
    for entry in extra {
        let pieces: Vec<&str> = entry
            .split_whitespace()
            .filter(|f| !f.starts_with([':', '#', '@']))
            .collect();
        if pieces.is_empty() {
            continue;
        }
        let tag = entry
            .split_whitespace()
            .find_map(|f| f.strip_prefix('@'))
            .filter(|t| !t.is_empty());
        let belongs = match tag {
            Some(t) => t == label,
            None => crate::calibrate::resembles_phrase(&pieces, phrase),
        };
        if !belongs {
            other_phrase += 1;
            continue;
        }
        let body = if pieces.iter().all(|p| tokens.contains(p)) && pieces[0].starts_with(WORD_START)
        {
            pieces.join(" ")
        } else {
            // Plain words: tokenize like the phrase (primary reading only).
            let plain = pieces.join(" ");
            match labelled_lines(&plain, tokens, tuning, &label, 1).first() {
                Some(l) => body_of(l),
                None => {
                    tracing::warn!(keyword = %entry, "ignoring extra wake keyword the model cannot spell");
                    continue;
                }
            }
        };
        if seen.contains(&body) {
            continue;
        }
        seen.push(body.clone());
        out.push(format!(
            "{body} :{:.2} #{:.2} @{label}",
            tuning.boost, tuning.threshold
        ));
    }
    if other_phrase > 0 {
        tracing::warn!(
            ignored = other_phrase,
            phrase,
            "ignoring wake keywords learned for a different wake phrase; run `emily wake calibrate` (or Train Wake Word in the menu) to train again"
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokens::tests::mini;

    #[test]
    fn sensitivity_mapping_is_monotonic_and_documented() {
        let lo = Tuning::from_sensitivity(0.0);
        let mid = Tuning::from_sensitivity(0.5);
        let hi = Tuning::from_sensitivity(1.0);
        assert_eq!(lo.boost, 1.25);
        assert!((lo.threshold - 0.40).abs() < 1e-6);
        assert_eq!(hi.boost, 3.25);
        assert!((hi.threshold - 0.02).abs() < 1e-6);
        assert!((mid.boost - 2.25).abs() < 1e-6);
        assert!((mid.threshold - 0.089).abs() < 1e-3, "{}", mid.threshold);
        let mut prev = Tuning::from_sensitivity(0.0);
        for i in 1..=20 {
            let t = Tuning::from_sensitivity(i as f32 / 20.0);
            assert!(t.boost > prev.boost && t.threshold < prev.threshold);
            prev = t;
        }
    }

    #[test]
    fn sensitivity_is_clamped() {
        assert_eq!(
            Tuning::from_sensitivity(-3.0),
            Tuning::from_sensitivity(0.0)
        );
        assert_eq!(Tuning::from_sensitivity(9.0), Tuning::from_sensitivity(1.0));
        assert_eq!(
            Tuning::from_sensitivity(f32::NAN),
            Tuning::from_sensitivity(0.5)
        );
    }

    #[test]
    fn line_format() {
        let lines = keyword_lines("Hey Emily", &mini(), 0.5);
        assert!(!lines.is_empty() && lines.len() <= MAX_LINES);
        assert_eq!(lines[0], "▁HE Y ▁E M IL Y :2.25 #0.09 @hey_emily");
        for l in &lines {
            let mut it = l.split_whitespace().rev();
            assert_eq!(it.next(), Some("@hey_emily"));
            assert!(it.next().is_some_and(|t| t.starts_with('#')));
            assert!(it.next().is_some_and(|t| t.starts_with(':')));
            // Every remaining field is a vocabulary piece.
            assert!(it.all(|t| mini().contains(t)), "{l}");
        }
    }

    fn bodies(phrase: &str) -> Vec<String> {
        keyword_lines(phrase, &mini(), 0.5)
            .iter()
            .map(|l| l.split(" :").next().unwrap_or_default().to_owned())
            .collect()
    }

    #[test]
    fn variants_cover_greetings_and_respellings() {
        let bodies = bodies("hey emily");
        // One word substituted at a time: the name first (emilie), then the measured
        // whole-phrase respelling (pay), then the greeting (hay, hi). Never a cross-product,
        // never the dropped "a", "he" or "emely".
        for expected in [
            "▁HE Y ▁E M IL I E",
            "▁PA Y ▁E M IL Y",
            "▁HAY ▁E M IL Y",
            "▁HI ▁E M IL Y",
        ] {
            assert!(
                bodies.contains(&expected.to_owned()),
                "{expected}: {bodies:?}"
            );
        }
        assert!(bodies.iter().all(|b| !b.starts_with("▁A ")), "{bodies:?}");
        assert!(bodies.len() <= MAX_LINES);
        assert_eq!(bodies[0], "▁HE Y ▁E M IL Y");
        let at = |b: &str| bodies.iter().position(|x| x == b).expect(b);
        assert!(
            at("▁HE Y ▁E M IL I E") < at("▁PA Y ▁E M IL Y"),
            "name respellings first"
        );
        for dropped in ["▁HE ▁E M IL Y", "▁HE Y ▁E ME LY"] {
            assert!(
                !bodies.contains(&dropped.to_owned()),
                "{dropped}: {bodies:?}"
            );
        }
        assert!(
            at("▁PA Y ▁E M IL Y") < at("▁HAY ▁E M IL Y"),
            "then phrase respellings"
        );
        let mut uniq = bodies.clone();
        uniq.sort();
        uniq.dedup();
        assert_eq!(uniq.len(), bodies.len(), "no duplicate lines");
    }

    #[test]
    fn nothing_that_sounds_like_a_common_word_is_a_variant() {
        // "amily" (as in "hey amily") was measured and rejected: it is one sound away from
        // "family", and so is "emotionally" from "emily". Neither may become a line.
        let joined = bodies("hey emily").join("|");
        for risky in ["▁A M IL Y", "▁FA", "▁E M O"] {
            assert!(!joined.contains(risky), "{risky} in {joined}");
        }
    }

    #[test]
    fn single_word_phrase_gets_no_greeting_variants() {
        let lines = keyword_lines("hi", &mini(), 0.5);
        assert!(lines[0].starts_with("▁HI "), "{lines:?}");
        assert!(lines.iter().all(|l| !l.starts_with("▁HE ")), "{lines:?}");
    }

    #[test]
    fn unspellable_or_empty_phrases_yield_nothing() {
        let t = mini();
        assert!(keyword_lines("", &t, 0.5).is_empty());
        assert!(keyword_lines("  ,, ", &t, 0.5).is_empty());
        assert!(keyword_lines("hey zzz", &t, 0.5).is_empty());
    }

    #[test]
    fn labels_have_no_spaces() {
        assert_eq!(label_for("  Hey,  Emily! "), "hey_emily");
        assert_eq!(label_for("OK"), "ok");
    }

    #[test]
    fn punctuation_and_case_are_normalized() {
        let t = mini();
        assert_eq!(
            keyword_lines("Hey, EMILY!", &t, 0.5),
            keyword_lines("hey emily", &t, 0.5)
        );
    }

    #[test]
    fn name_variants_are_the_spellings_the_lines_cover() {
        let names = name_variants("hey emily");
        assert_eq!(names, ["emily", "emilie"]);
        // Every one of them has a keyword line.
        let joined = bodies("hey emily");
        assert!(joined.iter().filter(|b| b.starts_with("▁HE Y ▁E")).count() >= 2);
        // An unknown name is just itself.
        assert_eq!(name_variants("ok computer"), ["computer"]);
        assert!(name_variants(" ,, ").is_empty());
        for phrase in ["hey emily"] {
            for n in name_variants(phrase) {
                assert!(
                    NEIGHBOURS
                        .iter()
                        .any(|(k, alts)| *k == n || alts.contains(&n.as_str())),
                    "{n} is not covered by the keyword table"
                );
            }
        }
    }

    #[test]
    fn stop_phrases_are_built_from_the_name() {
        assert_eq!(
            stop_phrases("Hey Emily"),
            ["emily stop", "stop emily", "Hey Emily stop"]
        );
        assert_eq!(
            stop_phrases("emily"),
            ["emily stop", "stop emily", "emily stop"][..2]
        );
        assert!(stop_phrases(" ,, ").is_empty());
        assert_eq!(stop_label_for("hey emily"), "emily_stop");
    }

    #[test]
    fn stop_lines_have_their_own_label_and_are_bounded() {
        let t = mini();
        let lines = stop_keyword_lines("hey emily", &t, 0.5);
        assert!(!lines.is_empty());
        assert!(
            lines.len() <= 3 * STOP_LINES_PER_PHRASE + BARE_STOP_LINES,
            "{}",
            lines.len()
        );
        assert!(
            lines.iter().all(|l| l.ends_with(" @emily_stop")),
            "{lines:?}"
        );
        let bodies: Vec<&str> = lines
            .iter()
            .map(|l| l.split(" :").next().unwrap_or_default())
            .collect();
        for expected in [
            "▁E M IL Y ▁ST OP",
            "▁ST OP ▁E M IL Y",
            "▁HE Y ▁E M IL Y ▁ST OP",
        ] {
            assert!(bodies.contains(&expected), "{expected} not in {bodies:?}");
        }
        // The bare word is there too, tuned stricter than the phrases.
        let bare = lines
            .iter()
            .find(|l| l.starts_with("▁ST OP :"))
            .expect("a bare stop line");
        let phrase = lines
            .iter()
            .find(|l| l.starts_with("▁E M IL Y ▁ST OP :"))
            .expect("a phrase line");
        let threshold = |l: &str| -> f32 {
            l.split(" #")
                .nth(1)
                .and_then(|t| t.split(' ').next())
                .and_then(|t| t.parse().ok())
                .expect("threshold")
        };
        assert!(threshold(bare) > threshold(phrase), "{bare} vs {phrase}");
        let mut uniq = bodies.clone();
        uniq.sort_unstable();
        uniq.dedup();
        assert_eq!(uniq.len(), bodies.len(), "no duplicates");
        // Wake and stop lines never share a label.
        assert!(
            keyword_lines("hey emily", &t, 0.5)
                .iter()
                .all(|l| l.ends_with("@hey_emily"))
        );
    }

    #[test]
    fn extra_keywords_accept_tokenized_lines_and_plain_words() {
        let t = mini();
        let builtin = keyword_lines("hey emily", &t, 0.5);
        let extra = vec![
            "▁HAY ▁E M I LY".to_owned(),
            "▁HAY ▁E M I LY :9.00 #0.50".to_owned(), // same body: duplicate
            "hay emilie".to_owned(),                 // plain words
            "▁HE Y ▁E M IL Y".to_owned(),            // identical to a built-in
            "zzz".to_owned(),                        // unspellable
            "   ".to_owned(),
        ];
        let lines = extra_keyword_lines(&extra, "hey emily", &t, 0.5, &builtin);
        assert!(
            lines.iter().all(|l| l.ends_with(" :2.25 #0.09 @hey_emily")),
            "{lines:?}"
        );
        let bodies: Vec<&str> = lines
            .iter()
            .map(|l| l.split(" :").next().unwrap_or_default())
            .collect();
        assert_eq!(bodies[0], "▁HAY ▁E M I LY");
        assert!(!bodies.contains(&"▁HE Y ▁E M IL Y"));
        assert_eq!(bodies.iter().filter(|b| **b == "▁HAY ▁E M I LY").count(), 1);
    }

    #[test]
    fn keywords_learned_for_another_phrase_are_ignored() {
        let t = mini();
        let extra = vec![
            // Calibrated for "hey jarvis": tagged, so dropped for "hey emily" ...
            "▁HAY ▁JA V AS @hey_jarvis".to_owned(),
            // ... and so is an old untagged one, whose letters are far from the new phrase.
            "▁HAY ▁JA V AS".to_owned(),
            "▁CHANGE ▁O M IS".to_owned(),
            // Tagged for this phrase: kept. Untagged but close to it: kept.
            "▁PA Y ▁E M IL I E @hey_emily".to_owned(),
            "▁HE ▁E M I LY".to_owned(),
        ];
        let lines = extra_keyword_lines(&extra, "hey emily", &t, 0.5, &[]);
        let bodies: Vec<&str> = lines
            .iter()
            .map(|l| l.split(" :").next().unwrap_or_default())
            .collect();
        assert_eq!(bodies, ["▁PA Y ▁E M IL I E", "▁HE ▁E M I LY"], "{lines:?}");
        // The same lines still serve the phrase they were learned for, which is honoured when a
        // config sets it: the tagged one, and the untagged ones that resemble "hey jarvis".
        let old = extra_keyword_lines(&extra, "hey jarvis", &t, 0.5, &[]);
        let old_bodies: Vec<&str> = old
            .iter()
            .map(|l| l.split(" :").next().unwrap_or_default())
            .collect();
        assert_eq!(old_bodies, ["▁HAY ▁JA V AS"], "{old:?}");
    }
}
