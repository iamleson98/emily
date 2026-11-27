//! Word error rate with the normalisation the eval uses.
//!
//! Both texts are Unicode-normalised (NFC), lower-cased, stripped of punctuation and split on
//! whitespace; apostrophes are dropped without splitting (`don't` becomes `dont` on both
//! sides). Accented letters (a name like "José") are kept as they are.
//!
//! Numbers are not normalised: "30" against "thirty" counts as an error.

use unicode_normalization::UnicodeNormalization;

/// Edit counts between a reference and a hypothesis, in words.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Wer {
    /// Reference words replaced by a different word.
    pub substitutions: usize,
    /// Reference words missing from the hypothesis.
    pub deletions: usize,
    /// Extra words in the hypothesis.
    pub insertions: usize,
    /// Words in the (normalised) reference.
    pub ref_words: usize,
}

impl Wer {
    /// Total word errors.
    pub fn errors(&self) -> usize {
        self.substitutions + self.deletions + self.insertions
    }

    /// `errors / ref_words`; may exceed 1.0 when the hypothesis has many insertions. An empty
    /// reference scores 0.0 for an empty hypothesis and 1.0 otherwise (the ratio is undefined).
    pub fn rate(&self) -> f64 {
        rate(self.errors(), self.ref_words)
    }
}

/// `errors / ref_words` with the empty-reference convention of [`Wer::rate`].
pub fn rate(errors: usize, ref_words: usize) -> f64 {
    if ref_words == 0 {
        if errors == 0 { 0.0 } else { 1.0 }
    } else {
        errors as f64 / ref_words as f64
    }
}

/// Normalise `text` to the words that are compared (see the module documentation).
pub fn normalize(text: &str) -> Vec<String> {
    let lowered: String = text.nfc().collect::<String>().to_lowercase();
    let cleaned: String = lowered
        .chars()
        .filter(|c| !matches!(c, '\'' | '\u{2019}' | '\u{2018}' | '\u{02BC}'))
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    cleaned.split_whitespace().map(str::to_owned).collect()
}

/// Word error rate between a reference and a hypothesis, after normalising both.
pub fn wer(reference: &str, hypothesis: &str) -> Wer {
    align(&normalize(reference), &normalize(hypothesis))
}

/// Minimum-edit alignment, then count substitutions, deletions and insertions along one
/// optimal path.
fn align(reference: &[String], hypothesis: &[String]) -> Wer {
    let (n, m) = (reference.len(), hypothesis.len());
    let mut cost = vec![vec![0usize; m + 1]; n + 1];
    for (i, row) in cost.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, slot) in cost[0].iter_mut().enumerate() {
        *slot = j;
    }
    for i in 1..=n {
        for j in 1..=m {
            let sub = cost[i - 1][j - 1] + usize::from(reference[i - 1] != hypothesis[j - 1]);
            cost[i][j] = sub.min(cost[i - 1][j] + 1).min(cost[i][j - 1] + 1);
        }
    }
    let mut out = Wer {
        ref_words: n,
        ..Wer::default()
    };
    let (mut i, mut j) = (n, m);
    while i > 0 || j > 0 {
        if i > 0 && j > 0 {
            let same = reference[i - 1] == hypothesis[j - 1];
            if cost[i][j] == cost[i - 1][j - 1] + usize::from(!same) {
                if !same {
                    out.substitutions += 1;
                }
                i -= 1;
                j -= 1;
                continue;
            }
        }
        if i > 0 && cost[i][j] == cost[i - 1][j] + 1 {
            out.deletions += 1;
            i -= 1;
        } else {
            out.insertions += 1;
            j -= 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_text_scores_zero() {
        let w = wer("What's the weather today?", "what's the weather today");
        assert_eq!(w.errors(), 0);
        assert_eq!(w.ref_words, 4);
        assert_eq!(w.rate(), 0.0);
    }

    #[test]
    fn counts_each_kind_of_error() {
        let sub = wer("the cat sat", "the dog sat");
        assert_eq!(
            (sub.substitutions, sub.deletions, sub.insertions),
            (1, 0, 0)
        );
        let del = wer("the cat sat", "the sat");
        assert_eq!(
            (del.substitutions, del.deletions, del.insertions),
            (0, 1, 0)
        );
        let ins = wer("the cat", "the big cat");
        assert_eq!(
            (ins.substitutions, ins.deletions, ins.insertions),
            (0, 0, 1)
        );
        assert!((sub.rate() - 1.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn empty_cases() {
        assert_eq!(wer("", "").rate(), 0.0);
        assert_eq!(wer("", "hello there").rate(), 1.0);
        let all_deleted = wer("one two three", "");
        assert_eq!(all_deleted.deletions, 3);
        assert_eq!(all_deleted.rate(), 1.0);
        assert_eq!(wer("...", "?!").ref_words, 0);
    }

    #[test]
    fn rate_can_exceed_one() {
        let w = wer("yes", "yes yes yes yes");
        assert_eq!(w.insertions, 3);
        assert_eq!(w.rate(), 3.0);
    }

    #[test]
    fn normalisation_handles_case_punctuation_and_whitespace() {
        assert_eq!(
            normalize("  Hello,   WORLD!\n How's it-going? "),
            ["hello", "world", "hows", "it", "going"]
        );
        // Typographic apostrophes are treated like plain ones.
        assert_eq!(normalize("don\u{2019}t"), normalize("don't"));
        assert_eq!(normalize("3.5 percent"), ["3", "5", "percent"]);
        assert_eq!(
            normalize("Jos\u{e9} Z\u{fc}rich"),
            ["jos\u{e9}", "z\u{fc}rich"]
        );
    }

    #[test]
    fn composed_and_decomposed_forms_are_equal() {
        let composed = "caf\u{e9}";
        let decomposed = "cafe\u{0301}";
        assert_eq!(wer(composed, decomposed).errors(), 0);
    }
}
