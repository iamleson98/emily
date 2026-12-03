//! What to tell the learner about how an attempt sounded: the sound that was wrong, how the
//! pitch goes, the reading moras coloured by how each went, and the slow version of a word.

use emily_plugin::{Segment, Tone};

use crate::engine::DrillItem;
use crate::engine::cards::plain;
use crate::grading::text;
use crate::romaji;
use crate::score::{Fault, ctc};

/// The kana of mora `index` of `kana`.
pub fn mora_text(kana: &str, index: usize) -> String {
    let chars = ctc::to_hiragana(kana);
    ctc::moras(&chars)
        .get(index)
        .map(|&(a, b)| chars[a..b].iter().collect())
        .unwrap_or_default()
}

/// `text` (hiragana, as the scorer writes it) in the script of `item`: katakana for an item
/// written in katakana, so a katakana drill never shows the hiragana twin of what it teaches.
pub fn in_script(item: &DrillItem, text: &str) -> String {
    match item.key.chars().next() {
        Some(c) if romaji::is_katakana(c) => romaji::katakana(text),
        _ => text.to_owned(),
    }
}

/// The kana of mora `index` of the item, in its own script.
pub fn item_mora(item: &DrillItem, index: usize) -> String {
    in_script(item, &mora_text(&item.kana, index))
}

/// What to tell the learner about a wrong sound or length on mora `mora`, with a `tip` on how to
/// make the sound when there is one. `spoken` is the word as the voice says it.
pub fn sound_hint(
    item: &DrillItem,
    spoken: &str,
    mora: usize,
    fault: &Fault,
    tip: Option<&str>,
) -> String {
    let said = item_mora(item, mora);
    let fault = match fault {
        Fault::Sound(heard) => Fault::Sound(in_script(item, heard)),
        Fault::Split(heard) => Fault::Split(in_script(item, heard)),
        other => other.clone(),
    };
    let tip = tip.map_or_else(String::new, |t| format!(" Tip: {t}"));
    format!(
        "Close: {}.{tip} Again: 「{spoken}」.",
        fault.describe(&said)
    )
}

/// The hint after the first miss of a word recall: its first sound. A one-sound word would be given
/// away by that, so it gets the first letter of its romaji instead ("It starts with M").
pub fn word_hint(item: &DrillItem) -> String {
    let chars = ctc::to_hiragana(&item.kana);
    if ctc::moras(&chars).len() > 1 {
        return format!("It starts with 「{}」.", item_mora(item, 0));
    }
    match item.romaji.chars().next() {
        Some(c) if !"aiueo".contains(c) => {
            format!("It starts with the letter {}.", c.to_ascii_uppercase())
        }
        _ => "It's only a vowel sound.".to_owned(),
    }
}

/// The cue after the first miss of a recall: the first sound, or for an English answer the first
/// letter.
pub fn cue_hint(item: &DrillItem) -> String {
    if !item.kind.spec().in_english {
        return word_hint(item);
    }
    match text::first_letter(&item.accepted()) {
        Some(letter) => format!("It starts with the letter {letter}."),
        None => "Think what it means.".to_owned(),
    }
}

/// How the word's pitch goes, in a few words: `「はし」 goes high, then low`.
pub fn pitch_hint(item: &DrillItem, spoken: &str) -> String {
    let word = format!("「{spoken}」");
    let Some(tones) = &item.tones else {
        return format!("{word}.");
    };
    if tones.first() == Some(&true) {
        return format!("{word} goes high, then low.");
    }
    match tones.iter().rposition(|&high| high) {
        Some(last) if last + 1 < tones.len() => format!(
            "{word} rises, then drops after 「{}」.",
            item_mora(item, last)
        ),
        _ => format!("{word} starts low and rises."),
    }
}

/// The reading with the moras in `marks` in the `mark` tone and the rest in green.
pub fn mora_map(item: &DrillItem, marks: &[usize], mark: Tone) -> Vec<Segment> {
    let chars = ctc::to_hiragana(&item.kana);
    ctc::moras(&chars)
        .iter()
        .enumerate()
        .map(|(i, &(a, b))| {
            let tone = if marks.contains(&i) { mark } else { Tone::Good };
            plain(
                &in_script(item, &chars[a..b].iter().collect::<String>()),
                tone,
            )
        })
        .collect()
}

/// The reading split into moras with pauses (こ、ん、に、ち、は).
pub fn slow(kana: &str) -> String {
    let chars = ctc::to_hiragana(kana);
    let parts: Vec<String> = ctc::moras(&chars)
        .iter()
        .map(|&(a, b)| chars[a..b].iter().collect())
        .collect();
    if parts.is_empty() {
        kana.to_owned()
    } else {
        parts.join("、")
    }
}
