//! Tokenization against the real `tokens.txt` (skipped when the model is absent).

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use javis_wake::{TokenTable, keyword_lines, models};

fn table() -> Option<(TokenTable, std::path::PathBuf)> {
    let dir = common::model_dir()?;
    let files = models::locate(&dir).expect("model files");
    Some((TokenTable::load(&files.tokens).expect("tokens"), dir))
}

/// Greedy longest-match is an approximation of sentencepiece's BPE. Check it against the
/// tokenizations shipped with the model: it must reproduce most of them, and wherever it
/// differs the shipped segmentation must be among `segmentations()` so it can be offered as an
/// alternative keyword line.
#[test]
fn greedy_approximates_the_shipped_keyword_examples() {
    let Some((t, dir)) = table() else { return };
    let raw = std::fs::read_to_string(dir.join("keywords_raw.txt")).expect("raw");
    let tokenized = std::fs::read_to_string(dir.join("keywords.txt")).expect("tokenized");
    let (mut total, mut exact) = (0, 0);
    for (phrase, expected) in raw.lines().zip(tokenized.lines()) {
        total += 1;
        let greedy: Vec<String> = phrase
            .split_whitespace()
            .flat_map(|w| t.segment_word(w).expect("spellable"))
            .collect();
        if greedy.join(" ") == expected {
            exact += 1;
            continue;
        }
        // Per word: the shipped pieces for each word must appear among the alternatives.
        let mut shipped = expected.split_whitespace().peekable();
        for w in phrase.split_whitespace() {
            let mut pieces = vec![shipped.next().expect("piece").to_owned()];
            while let Some(p) = shipped.peek() {
                if p.starts_with('▁') {
                    break;
                }
                pieces.push(shipped.next().expect("piece").to_owned());
            }
            let alts = t.segmentations(w, 100);
            assert!(alts.contains(&pieces), "{w}: {pieces:?} not in {alts:?}");
        }
    }
    assert_eq!(total, 9);
    assert!(
        exact >= 7,
        "greedy matched only {exact}/{total} shipped tokenizations"
    );
}

#[test]
fn real_vocabulary_is_uppercase_and_segments_the_wake_phrase() {
    let Some((t, _)) = table() else { return };
    assert!(t.is_uppercase());
    assert!(t.len() >= 500);
    assert_eq!(t.segment_word("HEY").expect("hey"), ["▁HE", "Y"]);
    assert_eq!(
        t.segment_word("EMILY").expect("emily"),
        ["▁E", "M", "IL", "Y"]
    );
    // The old name still spells, so a config that keeps "hey javis" works.
    assert_eq!(t.segment_word("JAVIS").expect("javis"), ["▁JA", "VI", "S"]);
    // Lower-case input must be adapted to the vocabulary's case by keyword_lines.
    let lines = keyword_lines("Hey Emily", &t, 0.5);
    assert!(lines[0].starts_with("▁HE Y ▁E M IL Y :"), "{}", lines[0]);
}

#[test]
fn every_generated_piece_exists_in_the_vocabulary() {
    let Some((t, _)) = table() else { return };
    for phrase in ["hey emily", "Hey, Emily!", "ok computer", "hello world"] {
        let lines = keyword_lines(phrase, &t, 0.5);
        assert!(!lines.is_empty(), "{phrase}");
        for l in &lines {
            for field in l.split_whitespace() {
                if !field.starts_with([':', '#', '@']) {
                    assert!(t.contains(field), "{field} (in `{l}`) is not in tokens.txt");
                }
            }
        }
    }
}
