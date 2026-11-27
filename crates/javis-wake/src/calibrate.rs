//! Personal wake-word calibration.
//!
//! The keyword spotter matches *token sequences*, and a 3.3 M-parameter model does not always
//! hear a given voice or accent as "▁HE Y ▁JA VI S": it may hear "▁HAY ▁JA V AS", "▁A ▁JOB IS"
//! or something else. Calibration records the user saying the wake phrase a few times, decodes
//! each recording with the very same model used as a plain recognizer, and turns what the model
//! *actually heard* into extra keyword lines. Those lines are then matched acoustically exactly
//! the way the model produced them, so the user's own pronunciation fires the detector.
//!
//! Guard rails keep this from adding lines that would make the assistant wake on ordinary
//! speech: only the part of the transcript that resembles the phrase is used, a hypothesis whose
//! letters are too far from the phrase is dropped (a noisy clip yielding "THE" or "I LOVE IS"),
//! and lines identical to the built-in ones are not repeated.

use std::path::Path;

use crate::detector::{Detector, WakeLabel};
use crate::error::WakeError;
use crate::ffi::Recognizer;
use crate::keywords::keyword_lines;
use crate::models::locate;
use crate::tokens::{TokenTable, WORD_START};

/// At most this many calibrated lines are returned (each adds CPU and false-wake risk).
pub const MAX_CALIBRATED_LINES: usize = 6;
/// A hypothesis needs at least this many pieces ...
const MIN_PIECES: usize = 2;
/// ... and at most this many.
const MAX_PIECES: usize = 12;
/// Largest normalized letter edit distance between a heard segment and the phrase (0 = same,
/// 1 = nothing in common). "HAY JAVAS" (0.25) and "A JAVIS" (0.38) pass; "I LOVE IS" (0.62)
/// and one-word noise like "THE" (0.9) do not.
const MAX_DISTANCE: f32 = 0.6;
/// Sensitivity at which candidate lines are verified (the default one).
const VERIFY_SENSITIVITY: f32 = 0.5;

/// Calibrate the wake word `phrase` to the voice in `clips` (16 kHz mono recordings of the user
/// saying it, ~1–3 s each; three is plenty).
///
/// Returns distinct pre-tokenized keyword lines (`▁HAY ▁JA V AS`, no boost/threshold/label:
/// those are applied from the sensitivity setting when the lines are loaded, see
/// [`crate::WakeOptions::extra_keywords`]), in the order first heard, excluding the lines the
/// detector already has for `phrase` and any hypothesis too unlike the phrase. The result is
/// empty when the built-in lines already cover how the model hears every clip.
///
/// Fails with [`WakeError::ModelMissing`] / [`WakeError::BadPhrase`] like the detector does.
pub fn calibrate(
    clips: &[Vec<f32>],
    model_dir: &Path,
    phrase: &str,
) -> Result<Vec<String>, WakeError> {
    let files = locate(model_dir)?;
    let table = TokenTable::load(&files.tokens)?;
    let builtin: Vec<String> = keyword_lines(phrase, &table, VERIFY_SENSITIVITY)
        .iter()
        .map(|l| body_of(l))
        .collect();
    if builtin.is_empty() {
        return Err(WakeError::BadPhrase(phrase.to_owned()));
    }
    let clips: Vec<&Vec<f32>> = clips.iter().filter(|c| !c.is_empty()).collect();
    let target = Target::new(phrase);

    // What the model hears in each clip, reduced to the part that is the wake phrase.
    let mut candidates: Vec<String> = Vec::new();
    {
        let mut recognizer = Recognizer::new(&files)?;
        for clip in &clips {
            let transcript = recognizer.transcribe(clip)?;
            tracing::debug!(tokens = ?transcript.tokens, "calibration clip decoded");
            let Some(pieces) = wake_segment(&transcript.tokens, &target, &table) else {
                continue;
            };
            let line = pieces.join(" ");
            if !builtin.contains(&line) && !candidates.contains(&line) {
                candidates.push(line);
            }
        }
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    // Keep only lines that earn their place: each must make the detector fire on a clip it
    // did not fire on before. A line that helps nothing is pure false-wake risk.
    let fires = |extra: &[String]| -> Result<Vec<bool>, WakeError> {
        let mut det = Detector::with_extra(model_dir, phrase, VERIFY_SENSITIVITY, extra)?;
        Ok(clips
            .iter()
            .map(|clip| {
                det.reset();
                det.scan(clip).iter().any(|d| d.label == WakeLabel::Wake)
            })
            .collect())
    };
    let mut covered = fires(&[])?;
    let mut accepted: Vec<String> = Vec::new();
    for candidate in candidates {
        if covered.iter().all(|c| *c) || accepted.len() >= MAX_CALIBRATED_LINES {
            break;
        }
        let mut trial = accepted.clone();
        trial.push(candidate.clone());
        let now = fires(&trial)?;
        if now.iter().zip(&covered).any(|(n, c)| *n && !*c) {
            tracing::debug!(line = %candidate, "calibration line accepted");
            for (c, n) in covered.iter_mut().zip(now) {
                *c |= n;
            }
            accepted.push(candidate);
        } else {
            tracing::debug!(line = %candidate, "calibration line dropped: it helps no clip");
        }
    }
    Ok(accepted)
}

/// What the model hears in `clip` (16 kHz mono) when used as a plain recognizer: the decoded
/// pieces, space-separated (`▁HAY ▁JA V AS`). A diagnostic for tuning and for showing the user
/// what calibration saw.
pub fn transcribe(clip: &[f32], model_dir: &Path) -> Result<String, WakeError> {
    let files = locate(model_dir)?;
    let mut recognizer = Recognizer::new(&files)?;
    Ok(recognizer.transcribe(clip)?.tokens.join(" "))
}

fn body_of(line: &str) -> String {
    line.split(" :").next().unwrap_or(line).trim().to_owned()
}

/// What the phrase looks like to the matcher.
struct Target {
    /// Number of words in the phrase.
    words: usize,
    /// Its letters, upper case, no spaces.
    letters: String,
}

impl Target {
    fn new(phrase: &str) -> Self {
        let words: Vec<String> = phrase
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_uppercase)
            .collect();
        Self {
            words: words.len().max(1),
            letters: words.concat(),
        }
    }
}

/// One word of a transcript: its pieces and its letters.
struct Word {
    pieces: Vec<String>,
    letters: String,
}

/// Group transcript tokens into words (a `▁` piece starts one), dropping special tokens.
fn words_of(tokens: &[String]) -> Vec<Word> {
    let mut words: Vec<Word> = Vec::new();
    for tok in tokens {
        if tok.starts_with('<') {
            continue; // <blk>, <unk>, <sos/eos>
        }
        if tok.starts_with(WORD_START) || words.is_empty() {
            words.push(Word {
                pieces: Vec::new(),
                letters: String::new(),
            });
        }
        if let Some(w) = words.last_mut() {
            w.pieces.push(tok.clone());
            w.letters.extend(
                tok.chars()
                    .filter(|c| c.is_alphabetic())
                    .flat_map(char::to_uppercase),
            );
        }
    }
    words
        .into_iter()
        .filter(|w| !w.letters.is_empty())
        .collect()
}

/// The pieces of the part of `tokens` that resembles the wake phrase, if any does well enough.
///
/// When the transcript has no more words than the phrase it is taken as a whole (the user was
/// asked to say just the phrase); with more, the window of consecutive words closest to the
/// phrase wins (earliest on ties).
fn wake_segment(tokens: &[String], target: &Target, table: &TokenTable) -> Option<Vec<String>> {
    let words = words_of(tokens);
    if words.is_empty() {
        return None;
    }
    let size = target.words.min(words.len());
    let (best, dist) = (0..=words.len() - size)
        .map(|start| {
            let letters: String = words[start..start + size]
                .iter()
                .map(|w| w.letters.as_str())
                .collect();
            (start, distance(&letters, &target.letters))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1))?;
    if dist > MAX_DISTANCE {
        return None;
    }
    let pieces: Vec<String> = words[best..best + size]
        .iter()
        .flat_map(|w| w.pieces.iter().cloned())
        .collect();
    let well_formed = (MIN_PIECES..=MAX_PIECES).contains(&pieces.len())
        && pieces[0].starts_with(WORD_START)
        && pieces.iter().all(|p| table.contains(p));
    well_formed.then_some(pieces)
}

/// Largest letter distance at which a learned line that carries no phrase tag (saved by an older
/// version) is still taken to belong to `phrase`. Stricter than [`MAX_DISTANCE`], which also has
/// to admit noisy hearings of the right phrase: here a line for another name must not slip
/// through ("HEY JAVIS" against "hey emily" is 0.62).
const MAX_UNTAGGED_DISTANCE: f32 = 0.5;

/// Does the pre-tokenized (or plain-word) learned line `pieces` plausibly stand for `phrase`?
/// Used to drop lines learned for a different wake phrase.
pub(crate) fn resembles_phrase(pieces: &[&str], phrase: &str) -> bool {
    let letters: String = pieces
        .iter()
        .filter(|p| !p.starts_with('<'))
        .flat_map(|p| p.chars())
        .filter(|c| c.is_alphabetic())
        .flat_map(char::to_uppercase)
        .collect();
    distance(&letters, &Target::new(phrase).letters) <= MAX_UNTAGGED_DISTANCE
}

/// Levenshtein distance between `a` and `b`, normalized by the longer length (0..=1).
fn distance(a: &str, b: &str) -> f32 {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let longest = a.len().max(b.len());
    if longest == 0 {
        return 0.0;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            let sub = prev[j] + usize::from(ca != cb);
            cur.push(sub.min(prev[j + 1] + 1).min(cur[j] + 1));
        }
        prev = cur;
    }
    prev[b.len()] as f32 / longest as f32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokens::tests::mini;

    fn toks(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_owned).collect()
    }

    fn segment(s: &str) -> Option<String> {
        wake_segment(&toks(s), &Target::new("hey javis"), &mini()).map(|p| p.join(" "))
    }

    #[test]
    fn distance_is_normalized_levenshtein() {
        assert_eq!(distance("HEYJAVIS", "HEYJAVIS"), 0.0);
        assert!((distance("HAYJAVAS", "HEYJAVIS") - 0.25).abs() < 1e-6);
        assert_eq!(distance("", ""), 0.0);
        assert_eq!(distance("ABC", ""), 1.0);
        assert!(distance("ILOVEIS", "HEYJAVIS") > MAX_DISTANCE);
    }

    #[test]
    fn untagged_lines_for_another_name_do_not_resemble_the_new_phrase() {
        fn line(l: &str) -> Vec<&str> {
            l.split_whitespace().collect()
        }
        // What "Hey Javis" calibration saved, against the phrase before and after the rename.
        for old in [
            "▁HE Y ▁JA VI S",
            "▁HAY ▁JA V AS",
            "▁CHANGE ▁O M IS",
            "▁JA VI S",
        ] {
            assert!(resembles_phrase(&line(old), "hey javis") || old.contains("CHANGE"));
            assert!(!resembles_phrase(&line(old), "hey emily"), "{old}");
        }
        // Spellings of the new phrase pass.
        for new in ["▁HE Y ▁E M IL Y", "▁PA Y ▁E M IL Y", "▁HE ▁E M IL I E"] {
            assert!(resembles_phrase(&line(new), "hey emily"), "{new}");
        }
    }

    #[test]
    fn a_phrase_like_transcript_becomes_a_line() {
        assert_eq!(segment("▁HAY ▁JA V AS").as_deref(), Some("▁HAY ▁JA V AS"));
        assert_eq!(segment("▁HE Y ▁JA VI S").as_deref(), Some("▁HE Y ▁JA VI S"));
        // Special tokens are ignored.
        assert_eq!(
            segment("<blk> ▁HAY ▁JA V AS <blk>").as_deref(),
            Some("▁HAY ▁JA V AS")
        );
    }

    #[test]
    fn the_phrase_is_found_inside_a_longer_transcript() {
        assert_eq!(
            segment("▁THE ▁HAY ▁JA V AS ▁A ▁THE").as_deref(),
            Some("▁HAY ▁JA V AS")
        );
    }

    #[test]
    fn transcripts_unlike_the_phrase_are_rejected() {
        assert_eq!(segment("▁THE"), None);
        assert_eq!(segment("▁A"), None);
        assert_eq!(segment("▁THE ▁A ▁THE"), None);
        assert_eq!(segment(""), None);
        assert_eq!(segment("<blk> <blk>"), None);
    }

    #[test]
    fn a_dropped_greeting_still_counts_when_close_enough() {
        // "JAVIS" alone: 3 of 8 letters missing (0.375).
        assert_eq!(segment("▁JA VI S").as_deref(), Some("▁JA VI S"));
    }

    #[test]
    fn badly_formed_hypotheses_are_dropped() {
        // A piece missing from the vocabulary (never produced by the model, but be safe).
        assert_eq!(segment("▁HAY ▁JA V ZZ"), None);
        // No word-start marker on the first piece only happens for malformed input: the
        // first piece of a word always starts a word, so this is fine, but a one-piece
        // hypothesis is below the minimum.
        assert_eq!(segment("▁JAR"), None);
    }

    #[test]
    fn words_are_grouped_by_the_word_start_marker() {
        let w = words_of(&toks("▁HE Y ▁JA VI S"));
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].letters, "HEY");
        assert_eq!(w[1].letters, "JAVIS");
        assert_eq!(w[1].pieces, ["▁JA", "VI", "S"]);
    }
}
