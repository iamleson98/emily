//! A small BM25 index, built per query over a small corpus.
//!
//! Tokenization is Unicode-aware: text is split on non-alphanumeric characters and lowercased,
//! so accented and other non-ASCII letters stay intact. A short English stopword list is
//! dropped from both documents and queries.

use std::collections::HashMap;

const K1: f32 = 1.2;
const B: f32 = 0.75;

const STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "but", "by", "for", "from", "has", "have", "he",
    "i", "if", "in", "into", "is", "it", "its", "me", "my", "of", "on", "or", "she", "so", "that",
    "the", "their", "them", "then", "there", "these", "they", "this", "to", "was", "we", "were",
    "what", "when", "which", "who", "will", "with", "you", "your",
];

/// Split `text` into lowercase alphanumeric tokens, dropping stopwords.
pub fn tokenize(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_lowercase)
        .filter(|t| !STOPWORDS.contains(&t.as_str()))
        .collect()
}

/// An immutable BM25 index over a list of documents.
#[derive(Debug, Clone)]
pub struct Bm25Index {
    term_freqs: Vec<HashMap<String, u32>>,
    lengths: Vec<usize>,
    doc_freq: HashMap<String, usize>,
    avg_len: f32,
}

impl Bm25Index {
    /// Index `docs`; document `i` in the input is document `i` in all results.
    pub fn new<I, S>(docs: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut term_freqs = Vec::new();
        let mut lengths = Vec::new();
        let mut doc_freq: HashMap<String, usize> = HashMap::new();
        for doc in docs {
            let tokens = tokenize(doc.as_ref());
            lengths.push(tokens.len());
            let mut tf: HashMap<String, u32> = HashMap::new();
            for t in tokens {
                *tf.entry(t).or_insert(0) += 1;
            }
            for term in tf.keys() {
                *doc_freq.entry(term.clone()).or_insert(0) += 1;
            }
            term_freqs.push(tf);
        }
        let total: usize = lengths.iter().sum();
        let avg_len = if lengths.is_empty() {
            0.0
        } else {
            total as f32 / lengths.len() as f32
        };
        Self {
            term_freqs,
            lengths,
            doc_freq,
            avg_len,
        }
    }

    /// Number of indexed documents.
    pub fn len(&self) -> usize {
        self.term_freqs.len()
    }

    /// True when no documents are indexed.
    pub fn is_empty(&self) -> bool {
        self.term_freqs.is_empty()
    }

    /// BM25 score of every document for `query` (same order as the input; 0.0 = no match).
    pub fn scores(&self, query: &str) -> Vec<f32> {
        let n = self.len() as f32;
        let mut query_terms = tokenize(query);
        query_terms.sort();
        query_terms.dedup();
        let mut out = vec![0.0_f32; self.len()];
        for term in &query_terms {
            let Some(&df) = self.doc_freq.get(term) else {
                continue;
            };
            let df = df as f32;
            let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
            for (i, tf) in self.term_freqs.iter().enumerate() {
                let Some(&f) = tf.get(term) else { continue };
                let f = f as f32;
                let norm = if self.avg_len > 0.0 {
                    1.0 - B + B * self.lengths[i] as f32 / self.avg_len
                } else {
                    1.0
                };
                out[i] += idf * f * (K1 + 1.0) / (f + K1 * norm);
            }
        }
        out
    }

    /// Top `limit` documents with a positive score as `(index, score)`, best first. Ties go to
    /// the lower index.
    pub fn rank(&self, query: &str, limit: usize) -> Vec<(usize, f32)> {
        let mut hits: Vec<(usize, f32)> = self
            .scores(query)
            .into_iter()
            .enumerate()
            .filter(|(_, s)| *s > 0.0)
            .collect();
        hits.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        hits.truncate(limit);
        hits
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizes_unicode_and_drops_stopwords() {
        assert_eq!(
            tokenize("The Phở quán, in Sài Gòn!"),
            vec!["phở", "quán", "sài", "gòn"]
        );
        assert!(tokenize("the and of").is_empty());
    }

    #[test]
    fn ranks_relevant_documents_first() {
        let docs = [
            "Likes hiking in the mountains on weekends",
            "Works on the Emily voice assistant project in Rust",
            "Prefers metric units, Celsius and kilometres",
            "Rust is the favourite language; Rust projects dominate",
        ];
        let idx = Bm25Index::new(docs);
        let hits = idx.rank("rust project", 10);
        assert_eq!(hits[0].0, 1);
        assert!(hits.iter().any(|h| h.0 == 3));
        assert!(!hits.iter().any(|h| h.0 == 0 || h.0 == 2));
        assert!(hits.windows(2).all(|w| w[0].1 >= w[1].1));
    }

    #[test]
    fn rare_terms_outweigh_common_ones() {
        let idx = Bm25Index::new(["rust is nice", "rust is fast", "rust kubernetes"]);
        let hits = idx.rank("rust kubernetes", 3);
        assert_eq!(hits[0].0, 2);
    }

    #[test]
    fn no_match_or_empty() {
        let idx = Bm25Index::new(["alpha beta"]);
        assert!(idx.rank("gamma", 5).is_empty());
        assert!(idx.rank("the", 5).is_empty());
        let empty = Bm25Index::new(Vec::<String>::new());
        assert!(empty.is_empty());
        assert!(empty.rank("x", 5).is_empty());
    }

    #[test]
    fn non_ascii_letters_match() {
        let idx = Bm25Index::new(["Lives near Zürich, in the Zürcher Oberland", "Likes coffee"]);
        assert_eq!(idx.rank("zürich", 5)[0].0, 0);
    }
}
