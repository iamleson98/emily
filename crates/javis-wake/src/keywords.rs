//! Turning a wake phrase into sherpa-onnx keyword lines, and mapping the user-facing
//! `wake_sensitivity` onto the spotter's tuning knobs.
//!
//! A keyword line looks like
//! `▁HE Y ▁JA VI S :1.80 #0.20 @hey_javis`:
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
/// wake phrase (lowercase). Seeded for "hey javis": TTS and human voices produce "hay",
/// "jarvis", "javas", "havies" and similar, and the 3.3 M model transcribes them as such
/// (measured with the model as a plain recognizer: "HAY JAVAS", "HEY JAVIS", "THEY HAVIES").
/// Extend this table when tuning another phrase. "a" (as in "a javis") was tried as a greeting
/// and removed: it lowered recall (it competes with the right line) and is the likeliest to
/// match ordinary speech.
const NEIGHBOURS: &[(&str, &[&str])] = &[
    ("hey", &["hay", "hi"]),
    ("hay", &["hey", "hi"]),
    ("hi", &["hey", "hay"]),
    ("javis", &["javas", "havis", "jarvis", "havies"]),
    ("jarvis", &["javas", "havis", "javis", "havies"]),
];

/// Every spelling of the assistant's name that the keyword lines cover: what the spotter can
/// fire on, and so what a transcript of the assistant's own speech may contain when it says its
/// name ("javis", "jarvis", "javas", "havis", "havies"). Lowercase. Callers use it to guard
/// against the assistant waking itself up when it says its own name.
pub fn name_variants() -> &'static [&'static str] {
    &["javis", "jarvis", "javas", "havis", "havies"]
}

/// The name part of a wake phrase: its last word (lowercase), e.g. `javis` for `hey javis`.
fn name_of(phrase: &str) -> String {
    phrase
        .split(|c: char| !(c.is_alphanumeric() || c == '\''))
        .rfind(|w| !w.is_empty())
        .map(str::to_lowercase)
        .unwrap_or_default()
}

/// The phrases that mean "stop talking" for the wake phrase `phrase`: `"<name> stop"`,
/// `"stop <name>"` and `"<phrase> stop"` (`javis stop`, `stop javis`, `hey javis stop`).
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

/// The sherpa `@label` of the stop keywords for `phrase`: `<name>_stop` (`javis_stop`).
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
    /// Measured on synthesized speech (28 `say` voices, see `tests/detection.rs`), the default
    /// detects "Hey Javis" for about three quarters of the voices and fired zero times on 76
    /// short and 406 s of continuous negative speech, even at the most sensitive end. Real rooms
    /// (TV, music, noise) are harsher than TTS, so the default stays in the middle: lower
    /// `wake_sensitivity` if it wakes by itself.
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
    for i in (0..lower.len()).rev() {
        // Greeting swaps only make sense in front of a name, not for a one-word phrase.
        let swappable = lower.len() > 1 || !GREETINGS.contains(&lower[i].as_str());
        let Some((_, alts)) = NEIGHBOURS.iter().find(|(k, _)| *k == lower[i] && swappable) else {
            continue;
        };
        for alt in *alts {
            let mut v = lower.clone();
            v[i] = (*alt).to_owned();
            variants.push(v);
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
/// 1. alternative *spellings* from [`NEIGHBOURS`] ("hey"/"hay"/"hi"/"a", "javis"/"javas"/
///    "havis"/"jarvis"/...), one word substituted at a time, each segmented greedily;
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
    for p in stop_phrases(phrase) {
        for line in labelled_lines(&p, tokens, tuning, &label, STOP_LINES_PER_PHRASE) {
            if !out.contains(&line) {
                out.push(line);
            }
        }
    }
    out
}

/// Turn user-supplied extra keywords into wake lines (label [`label_for`]`(phrase)`, tuning from
/// `sensitivity`). Each entry is either a pre-tokenized line as returned by
/// [`crate::calibrate`] (`▁HEY ▁JA V AS`, optional `:boost #threshold @label` fields are
/// ignored and replaced) or plain words, which are tokenized like the phrase itself. Entries
/// that cannot be expressed with the vocabulary are skipped (with a warning); duplicates of
/// each other or of `existing` lines are dropped.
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
    for entry in extra {
        let pieces: Vec<&str> = entry
            .split_whitespace()
            .filter(|f| !f.starts_with([':', '#', '@']))
            .collect();
        if pieces.is_empty() {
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
        let lines = keyword_lines("Hey Javis", &mini(), 0.5);
        assert!(!lines.is_empty() && lines.len() <= MAX_LINES);
        assert_eq!(lines[0], "▁HE Y ▁JA VI S :2.25 #0.09 @hey_javis");
        for l in &lines {
            let mut it = l.split_whitespace().rev();
            assert_eq!(it.next(), Some("@hey_javis"));
            assert!(it.next().is_some_and(|t| t.starts_with('#')));
            assert!(it.next().is_some_and(|t| t.starts_with(':')));
            // Every remaining field is a vocabulary piece.
            assert!(it.all(|t| mini().contains(t)), "{l}");
        }
    }

    #[test]
    fn variants_cover_greetings_and_respellings() {
        let t = mini();
        let lines = keyword_lines("hey javis", &t, 0.5);
        let bodies: Vec<String> = lines
            .iter()
            .map(|l| l.split(" :").next().unwrap_or_default().to_owned())
            .collect();
        // One word substituted at a time: the name first (javas, havis, jarvis, ...), then the
        // greeting (hay, hi). Never a cross-product, never the dropped "a".
        assert!(bodies.contains(&"▁HE Y ▁JAR VI S".to_owned()), "{bodies:?}");
        assert!(bodies.contains(&"▁HI ▁JA VI S".to_owned()), "{bodies:?}");
        assert!(bodies.iter().all(|b| !b.starts_with("▁A ")), "{bodies:?}");
        assert!(bodies.len() <= MAX_LINES);
        assert_eq!(bodies[0], "▁HE Y ▁JA VI S");
        let hey_javas = bodies.iter().position(|b| b.starts_with("▁HE Y ▁JA V A"));
        let hi_javis = bodies.iter().position(|b| b == "▁HI ▁JA VI S");
        assert!(
            hey_javas < hi_javis,
            "name variants come before greeting variants"
        );
        let mut uniq = bodies.clone();
        uniq.sort();
        uniq.dedup();
        assert_eq!(uniq.len(), bodies.len(), "no duplicate lines");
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
        assert_eq!(label_for("  Hey,  Javis! "), "hey_javis");
        assert_eq!(label_for("OK"), "ok");
    }

    #[test]
    fn punctuation_and_case_are_normalized() {
        let t = mini();
        assert_eq!(
            keyword_lines("Hey, JAVIS!", &t, 0.5),
            keyword_lines("hey javis", &t, 0.5)
        );
    }

    #[test]
    fn name_variants_are_the_spellings_the_lines_cover() {
        let names = name_variants();
        assert_eq!(names[0], "javis");
        for n in names {
            assert!(
                NEIGHBOURS
                    .iter()
                    .any(|(k, alts)| k == n || alts.contains(n)),
                "{n} is not covered by the keyword table"
            );
        }
        for (k, alts) in NEIGHBOURS.iter().filter(|(k, _)| k.starts_with("ja")) {
            assert!(names.contains(k));
            assert!(alts.iter().all(|a| names.contains(a)), "{alts:?}");
        }
    }

    #[test]
    fn stop_phrases_are_built_from_the_name() {
        assert_eq!(
            stop_phrases("Hey Javis"),
            ["javis stop", "stop javis", "Hey Javis stop"]
        );
        assert_eq!(
            stop_phrases("javis"),
            ["javis stop", "stop javis", "javis stop"][..2]
        );
        assert!(stop_phrases(" ,, ").is_empty());
        assert_eq!(stop_label_for("hey javis"), "javis_stop");
    }

    #[test]
    fn stop_lines_have_their_own_label_and_are_bounded() {
        let t = mini();
        let lines = stop_keyword_lines("hey javis", &t, 0.5);
        assert!(!lines.is_empty());
        assert!(lines.len() <= 3 * STOP_LINES_PER_PHRASE, "{}", lines.len());
        assert!(
            lines.iter().all(|l| l.ends_with(" @javis_stop")),
            "{lines:?}"
        );
        let bodies: Vec<&str> = lines
            .iter()
            .map(|l| l.split(" :").next().unwrap_or_default())
            .collect();
        for expected in [
            "▁JA VI S ▁ST OP",
            "▁ST OP ▁JA VI S",
            "▁HE Y ▁JA VI S ▁ST OP",
        ] {
            assert!(bodies.contains(&expected), "{expected} not in {bodies:?}");
        }
        let mut uniq = bodies.clone();
        uniq.sort_unstable();
        uniq.dedup();
        assert_eq!(uniq.len(), bodies.len(), "no duplicates");
        // Wake and stop lines never share a label.
        assert!(
            keyword_lines("hey javis", &t, 0.5)
                .iter()
                .all(|l| l.ends_with("@hey_javis"))
        );
    }

    #[test]
    fn extra_keywords_accept_tokenized_lines_and_plain_words() {
        let t = mini();
        let builtin = keyword_lines("hey javis", &t, 0.5);
        let extra = vec![
            "▁HAY ▁JA V AS".to_owned(),
            "▁HAY ▁JA V AS :9.00 #0.50 @whatever".to_owned(), // same body: duplicate
            "hay javas".to_owned(),                           // plain words
            "▁HE Y ▁JA VI S".to_owned(),                      // identical to a built-in
            "zzz".to_owned(),                                 // unspellable
            "   ".to_owned(),
        ];
        let lines = extra_keyword_lines(&extra, "hey javis", &t, 0.5, &builtin);
        assert!(
            lines.iter().all(|l| l.ends_with(" :2.25 #0.09 @hey_javis")),
            "{lines:?}"
        );
        let bodies: Vec<&str> = lines
            .iter()
            .map(|l| l.split(" :").next().unwrap_or_default())
            .collect();
        assert_eq!(bodies[0], "▁HAY ▁JA V AS");
        assert!(!bodies.contains(&"▁HE Y ▁JA VI S"));
        assert_eq!(bodies.iter().filter(|b| **b == "▁HAY ▁JA V AS").count(), 1);
    }
}
