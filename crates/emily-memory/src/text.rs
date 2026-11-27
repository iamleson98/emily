//! Text helpers shared by the index, retrieval and duplicate detection: term extraction, FTS
//! query building, a stable content hash and similarity measures.

use std::collections::HashSet;

use crate::bm25::tokenize;

/// Lowercase alphanumeric terms of `text` with English stopwords removed, in order.
pub fn terms(text: &str) -> Vec<String> {
    tokenize(text)
}

/// Build an FTS5 `MATCH` expression that ORs every distinct term of `query` (each quoted, so
/// user text can never inject FTS syntax). `None` when the query has no usable terms.
pub fn fts_query(query: &str) -> Option<String> {
    let mut seen = HashSet::new();
    let parts: Vec<String> = terms(query)
        .into_iter()
        .filter(|t| seen.insert(t.clone()))
        .take(32)
        .map(|t| format!("\"{}\"", t.replace('"', "")))
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" OR "))
    }
}

/// A crude English stem used only for duplicate detection ("replies" ~ "reply", "likes" ~
/// "like"): strips common plural / verb endings from words longer than 3 characters.
pub fn light_stem(word: &str) -> String {
    let w = word;
    let n = w.chars().count();
    if n <= 3 {
        return w.to_string();
    }
    if let Some(s) = w.strip_suffix("ies") {
        return format!("{s}y");
    }
    for suf in ["ing", "ed", "es", "s"] {
        if let Some(s) = w.strip_suffix(suf)
            && s.chars().count() >= 3
        {
            return s.to_string();
        }
    }
    w.to_string()
}

fn stem_set(text: &str) -> HashSet<String> {
    terms(text).iter().map(|t| light_stem(t)).collect()
}

/// Jaccard similarity of the stemmed term sets of two strings (0 when either is empty).
pub fn term_jaccard(a: &str, b: &str) -> f32 {
    let (sa, sb) = (stem_set(a), stem_set(b));
    if sa.is_empty() || sb.is_empty() {
        return 0.0;
    }
    let inter = sa.intersection(&sb).count() as f32;
    let union = sa.union(&sb).count() as f32;
    inter / union
}

/// Stable 128-bit FNV-1a hash of `text` as 32 hex characters. Stable across Rust versions and
/// platforms (unlike `DefaultHasher`), so it can be stored on disk.
pub fn content_hash(text: &str) -> String {
    const OFFSET: u128 = 0x6c62272e07bb014262b821756295c58d;
    const PRIME: u128 = 0x0000000001000000000000000000013b;
    let mut h = OFFSET;
    for b in text.as_bytes() {
        h ^= u128::from(*b);
        h = h.wrapping_mul(PRIME);
    }
    format!("{h:032x}")
}

/// Merge `new` into `old` without losing facts: keep `old` if it already contains `new`
/// (case-insensitively), use `new` if it already contains all of `old`, otherwise append.
pub fn merge_content(old: &str, new: &str) -> String {
    let (old_t, new_t) = (old.trim(), new.trim());
    let (old_l, new_l) = (old_t.to_lowercase(), new_t.to_lowercase());
    if old_t.is_empty() || (new_l != old_l && new_l.contains(&old_l)) {
        return new_t.to_string();
    }
    if new_t.is_empty() || old_l.contains(&new_l) {
        return old_t.to_string();
    }
    let sep = if old_t.ends_with(['.', '!', '?', '。']) {
        " "
    } else {
        ". "
    };
    format!("{old_t}{sep}{new_t}")
}

/// The text that is embedded for a memory.
pub fn passage_text(title: &str, content: &str) -> String {
    format!("{title}. {content}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fts_query_quotes_and_dedupes() {
        assert_eq!(
            fts_query("The rust, rust \"project\"").as_deref(),
            Some("\"rust\" OR \"project\"")
        );
        assert_eq!(fts_query("the of and"), None);
    }

    #[test]
    fn jaccard_catches_reordered_titles() {
        assert!(term_jaccard("Prefers English replies", "Prefers replies in English") > 0.99);
        assert!(term_jaccard("Likes coffee", "Likes tea") < 0.5);
    }

    #[test]
    fn hash_is_stable() {
        assert_eq!(content_hash("a"), content_hash("a"));
        assert_ne!(content_hash("a"), content_hash("b"));
        assert_eq!(content_hash("").len(), 32);
    }
}
