//! Retrieval: FTS5 BM25 and (optional) exact-cosine semantic search fused with reciprocal rank
//! fusion, then small boosts; plus near-duplicate detection and embedder management.
//!
//! Scoring, for each candidate memory `m`:
//!
//! ```text
//! rrf   = 1/(60 + rank_bm25) + 1/(60 + rank_semantic)      (a missing list contributes 0)
//! tier  = 0.6 for episodes, 1.0 otherwise; for past-tense queries episodes get 1.5
//! boost = 1 + 0.15*pinned + 0.10*min(1, ln(1+use_count)/ln(11))
//!           + 0.10*exp(-days_since_last_touched/30)
//!           + (episode and past query ? 0.5*exp(-days_since_created/14) : 0)
//! score = rrf * tier * boost
//! ```
//!
//! Without an embedder only the BM25 list exists, and everything else is unchanged.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::Utc;

use crate::embed::{EmbedKind, Embedder, dot, normalize};
use crate::error::MemoryError;
use crate::model::{Memory, MemoryKind};
use crate::store::MemoryStore;
use crate::text::{content_hash, fts_query, passage_text, term_jaccard};

/// Reciprocal-rank-fusion constant.
const RRF_K: f32 = 60.0;
/// How many candidates each retriever contributes.
const CANDIDATES: usize = 50;
/// Words that only signal "about the past" and are dropped from the keyword query.
const PAST_CUES: &[&str] = &[
    "talk",
    "talked",
    "discuss",
    "discussed",
    "last",
    "week",
    "month",
    "yesterday",
    "earlier",
    "ago",
    "previous",
    "previously",
    "recently",
    "recent",
    "did",
    "say",
    "said",
    "conversation",
    "chat",
    "time",
    "night",
    "other",
    "day",
    "morning",
    "spoke",
    "speak",
    "remember",
    "about",
];

/// Options for [`MemoryStore::recall`].
#[derive(Debug, Clone)]
pub struct RecallOptions {
    /// Maximum number of hits.
    pub limit: usize,
    /// `Some(true)`/`Some(false)` forces the past-tense mode; `None` detects it from the query.
    pub about_past: Option<bool>,
}

impl Default for RecallOptions {
    fn default() -> Self {
        Self {
            limit: 5,
            about_past: None,
        }
    }
}

/// One retrieval result.
#[derive(Debug, Clone)]
pub struct Hit {
    /// The memory.
    pub memory: Memory,
    /// Final fused and boosted score (higher is better; only comparable within one query).
    pub score: f32,
    /// 1-based BM25 rank, when the keyword search found it.
    pub bm25_rank: Option<usize>,
    /// Cosine similarity, when the semantic search found it.
    pub cosine: Option<f32>,
}

/// Whether a query asks about earlier conversations ("what did we talk about last week").
pub fn is_about_past(query: &str) -> bool {
    let q = format!(" {} ", query.to_lowercase());
    const CUES: &[&str] = &[
        "yesterday",
        "last week",
        "last month",
        "last night",
        "last year",
        "last time",
        "the other day",
        "a while ago",
        "days ago",
        "weeks ago",
        "months ago",
        "earlier today",
        "this morning",
        "what did we",
        "did we talk",
        "did we discuss",
        "we talked",
        "we discussed",
        "we spoke",
        "remember when",
        "previous conversation",
        "previous chat",
        "our last",
        "our previous",
        "recently",
    ];
    CUES.iter().any(|c| q.contains(c))
}

fn lexical_query(query: &str, past: bool) -> String {
    if !past {
        return query.to_string();
    }
    query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !PAST_CUES.contains(&w.to_lowercase().as_str()))
        .collect::<Vec<_>>()
        .join(" ")
}

impl MemoryStore {
    /// Plug in (or remove, with `None`) the embedder at runtime. Vectors already stored for
    /// the same [`Embedder::model_id`] are reused; call [`embed_pending`](Self::embed_pending)
    /// (e.g. in the background) to compute the missing ones. With `None` everything falls back
    /// to BM25 and the in-RAM vector cache is freed.
    pub fn set_embedder(&self, embedder: Option<Arc<dyn Embedder>>) {
        let mut cache = self
            .vectors
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.items = None;
        cache.model = embedder
            .as_ref()
            .map(|e| e.model_id().to_string())
            .unwrap_or_default();
        drop(cache);
        *self
            .embedder
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = embedder;
    }

    /// The current embedder, if any.
    pub fn embedder(&self) -> Option<Arc<dyn Embedder>> {
        self.embedder
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Compute and store vectors for memories that lack one for the current model, `batch`
    /// at a time. Returns how many were embedded. Safe to call repeatedly; does nothing
    /// without an embedder.
    pub fn embed_pending(&self, batch: usize) -> Result<usize, MemoryError> {
        let Some(e) = self.embedder() else {
            return Ok(0);
        };
        let model = e.model_id().to_string();
        let missing = self
            .with_index(|ix| ix.missing_vectors(&model))
            .unwrap_or_default();
        let mut done = 0;
        for chunk in missing.chunks(batch.max(1)) {
            let texts: Vec<String> = {
                let map = self.read();
                chunk
                    .iter()
                    .map(|(id, _)| {
                        map.get(id)
                            .map(|m| passage_text(&m.title, &m.content))
                            .unwrap_or_default()
                    })
                    .collect()
            };
            let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
            let vecs = e.embed(&refs, EmbedKind::Passage)?;
            for ((id, hash), mut v) in chunk.iter().zip(vecs) {
                normalize(&mut v);
                self.with_index(|ix| ix.put_vector(hash, &model, &v));
                self.cache_vector(&model, id, v);
                done += 1;
            }
        }
        Ok(done)
    }

    /// Embed one memory now (after it was written). Best effort: failures are logged.
    pub(crate) fn ensure_vector(&self, m: &Memory) {
        let Some(e) = self.embedder() else { return };
        let model = e.model_id().to_string();
        let text = passage_text(&m.title, &m.content);
        let hash = content_hash(&text);
        match e.embed(&[&text], EmbedKind::Passage) {
            Ok(mut vs) if !vs.is_empty() => {
                let mut v = vs.swap_remove(0);
                normalize(&mut v);
                self.with_index(|ix| ix.put_vector(&hash, &model, &v));
                self.cache_vector(&model, &m.id, v);
            }
            Ok(_) => {}
            Err(err) => tracing::warn!(error = %err, id = %m.id, "could not embed memory"),
        }
    }

    fn cache_vector(&self, model: &str, id: &str, v: Vec<f32>) {
        let mut cache = self
            .vectors
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache.model != model {
            return;
        }
        if let Some(items) = cache.items.as_mut() {
            items.retain(|(i, _)| i != id);
            items.push((id.to_string(), v));
        }
    }

    /// Cosine similarity of `query_vec` to every cached vector (loading the cache on first use).
    fn semantic_scan(&self, e: &dyn Embedder, query_vec: &[f32], min: f32) -> Vec<(String, f32)> {
        let model = e.model_id().to_string();
        {
            let cache = self
                .vectors
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if cache.model == model
                && let Some(items) = &cache.items
            {
                return scan(items, query_vec, min);
            }
        }
        let loaded = self
            .with_index(|ix| ix.load_vectors(&model, e.dim()))
            .unwrap_or_default();
        let mut cache = self
            .vectors
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.model = model;
        let out = scan(&loaded, query_vec, min);
        cache.items = Some(loaded);
        out
    }

    fn embed_query(&self, e: &dyn Embedder, text: &str) -> Option<Vec<f32>> {
        match e.embed(&[text], EmbedKind::Query) {
            Ok(mut v) if !v.is_empty() => {
                let mut q = v.swap_remove(0);
                normalize(&mut q);
                Some(q)
            }
            Ok(_) => None,
            Err(err) => {
                tracing::warn!(error = %err, "query embedding failed; using keywords only");
                None
            }
        }
    }

    /// Hybrid retrieval over active memories (see the module docs for the formula). Does not
    /// record usage; callers that surface the hits to the model call [`touch`](Self::touch).
    pub fn recall(&self, query: &str, opts: &RecallOptions) -> Vec<Hit> {
        let past = opts.about_past.unwrap_or_else(|| is_about_past(query));
        let now = Utc::now();

        // Keyword list.
        let expr = fts_query(&lexical_query(query, past));
        let bm25: Vec<(String, f32)> = expr
            .and_then(|x| self.with_index(|ix| ix.fts_search(&x, CANDIDATES)))
            .unwrap_or_default();

        // Semantic list.
        let mut cosine: HashMap<String, f32> = HashMap::new();
        let mut semantic: Vec<(String, f32)> = Vec::new();
        if let Some(e) = self.embedder()
            && !query.trim().is_empty()
            && let Some(q) = self.embed_query(&*e, query)
        {
            let floor = e.min_similarity();
            semantic = self.semantic_scan(&*e, &q, floor);
            semantic.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            semantic.truncate(CANDIDATES);
            cosine = semantic.iter().cloned().collect();
        }

        let map = self.read();
        let active = |id: &str| map.get(id).filter(|m| m.is_active(now));
        let mut fused: HashMap<&str, (f32, Option<usize>)> = HashMap::new();
        let mut rank = 0;
        for (id, _) in &bm25 {
            if active(id).is_some() {
                rank += 1;
                let e = fused.entry(id).or_insert((0.0, None));
                e.0 += 1.0 / (RRF_K + rank as f32);
                e.1 = Some(rank);
            }
        }
        rank = 0;
        for (id, _) in &semantic {
            if active(id).is_some() {
                rank += 1;
                fused.entry(id).or_insert((0.0, None)).0 += 1.0 / (RRF_K + rank as f32);
            }
        }
        // "What did we talk about last week?" has no keywords: fall back to the newest episodes.
        if past && fused.is_empty() {
            let mut eps: Vec<&Memory> = map
                .values()
                .filter(|m| m.kind == MemoryKind::Episode && m.is_active(now))
                .collect();
            eps.sort_by_key(|m| std::cmp::Reverse(m.created));
            for (i, m) in eps.iter().take(opts.limit.max(5)).enumerate() {
                fused.insert(m.id.as_str(), (1.0 / (RRF_K + (i + 1) as f32), None));
            }
        }

        let mut hits: Vec<Hit> = fused
            .into_iter()
            .filter_map(|(id, (rrf, bm25_rank))| {
                let m = active(id)?;
                let score = rrf * tier_and_boost(m, past, now);
                Some(Hit {
                    memory: m.clone(),
                    score,
                    bm25_rank,
                    cosine: cosine.get(id).copied(),
                })
            })
            .collect();
        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.memory.id.cmp(&b.memory.id))
        });
        hits.truncate(opts.limit);
        hits
    }

    /// Hybrid search returning `(memory, score)`, best first (see [`recall`](Self::recall)).
    pub fn search(&self, query: &str, limit: usize) -> Vec<(Memory, f32)> {
        self.recall(
            query,
            &RecallOptions {
                limit,
                about_past: None,
            },
        )
        .into_iter()
        .map(|h| (h.memory, h.score))
        .collect()
    }

    /// The nearest existing active non-episode memory if it is a near-duplicate of the
    /// `(title, content)` about to be added, with its similarity. See
    /// [`near_duplicates`](Self::near_duplicates).
    pub fn find_near_duplicate(&self, title: &str, content: &str) -> Option<(Memory, f32)> {
        self.near_duplicates(title, content, None, 1)
            .into_iter()
            .next()
    }

    /// Active non-episode memories (other than `exclude`) that are near-duplicates of
    /// `(title, content)`, most similar first, at most `max`. Lexical rule: stemmed-term
    /// Jaccard of titles >= 0.75, or of contents >= 0.8, or both >= 0.5. When an embedder is
    /// present, cosine >= [`Embedder::duplicate_similarity`] also counts.
    pub fn near_duplicates(
        &self,
        title: &str,
        content: &str,
        exclude: Option<&str>,
        max: usize,
    ) -> Vec<(Memory, f32)> {
        let now = Utc::now();
        let mut candidates: HashMap<String, f32> = HashMap::new();
        if let Some(x) = fts_query(&format!("{title} {title} {content}")) {
            for (id, _) in self
                .with_index(|ix| ix.fts_search(&x, 12))
                .unwrap_or_default()
            {
                candidates.insert(id, 0.0);
            }
        }
        if let Some(e) = self.embedder()
            && let Some(q) = self.embed_query(&*e, &passage_text(title, content))
        {
            for (id, s) in self.semantic_scan(&*e, &q, e.duplicate_similarity()) {
                candidates.insert(id, s);
            }
        }
        let map = self.read();
        let mut found: Vec<(Memory, f32)> = Vec::new();
        for (id, cos) in candidates {
            if exclude == Some(id.as_str()) {
                continue;
            }
            let Some(m) = map.get(&id) else { continue };
            if !m.is_active(now) || m.kind == MemoryKind::Episode {
                continue;
            }
            let tj = term_jaccard(title, &m.title);
            let cj = term_jaccard(content, &m.content);
            let lexical = tj >= 0.75 || cj >= 0.8 || (tj >= 0.5 && cj >= 0.5);
            if lexical || cos > 0.0 {
                found.push((m.clone(), cos.max(tj.max(cj))));
            }
        }
        found.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.id.cmp(&b.0.id)));
        found.truncate(max);
        found
    }
}

fn scan(items: &[(String, Vec<f32>)], q: &[f32], min: f32) -> Vec<(String, f32)> {
    items
        .iter()
        .filter(|(_, v)| v.len() == q.len())
        .map(|(id, v)| (id, dot(v, q)))
        .filter(|(_, s)| *s >= min)
        .map(|(id, s)| (id.clone(), s))
        .collect()
}

fn tier_and_boost(m: &Memory, past: bool, now: chrono::DateTime<Utc>) -> f32 {
    let episode = m.kind == MemoryKind::Episode;
    let tier = match (episode, past) {
        (true, true) => 1.5,
        (true, false) => 0.6,
        _ => 1.0,
    };
    let days = |t: chrono::DateTime<Utc>| ((now - t).num_seconds().max(0) as f32) / 86_400.0;
    let uses = ((1.0 + m.life.use_count as f32).ln() / 11.0_f32.ln()).min(1.0);
    let mut boost = 1.0
        + if m.pinned { 0.15 } else { 0.0 }
        + 0.10 * uses
        + 0.10 * (-days(m.last_touched()) / 30.0).exp();
    if episode && past {
        boost += 0.5 * (-days(m.created) / 14.0).exp();
    }
    tier * boost
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_past_queries() {
        for q in [
            "what did we talk about last week",
            "Yesterday's chat?",
            "remember when we planned the trip",
            "the last time we spoke",
        ] {
            assert!(is_about_past(q), "{q}");
        }
        for q in ["where do I live", "my sister's name", "favourite food"] {
            assert!(!is_about_past(q), "{q}");
        }
    }

    #[test]
    fn past_cues_are_dropped_from_keywords() {
        assert_eq!(
            fts_query(&lexical_query(
                "what did we discuss about the kayak trip last week",
                true
            ))
            .as_deref(),
            Some("\"kayak\" OR \"trip\"")
        );
    }

    use crate::embed::HashedNgramEmbedder;
    use crate::model::MemoryDraft;
    use crate::testutil::TempDir;

    /// An embedder with another model id, to prove vectors are keyed by model.
    struct Other(HashedNgramEmbedder);
    impl Embedder for Other {
        fn dim(&self) -> usize {
            self.0.dim()
        }
        fn embed(&self, t: &[&str], k: EmbedKind) -> Result<Vec<Vec<f32>>, MemoryError> {
            self.0.embed(t, k)
        }
        fn model_id(&self) -> &str {
            "other-model"
        }
    }

    fn put(store: &MemoryStore, title: &str, kind: MemoryKind, content: &str) -> Memory {
        store
            .upsert(MemoryDraft {
                id: None,
                title: title.into(),
                kind,
                content: content.into(),
                pinned: false,
            })
            .unwrap()
    }

    #[test]
    fn embedder_can_be_loaded_unloaded_and_swapped() {
        let dir = TempDir::new();
        let store = MemoryStore::open(&dir.path().join("m")).unwrap();
        put(
            &store,
            "Owns a bicycle",
            MemoryKind::Fact,
            "Red commuter bicycles are great.",
        );
        put(&store, "Likes tea", MemoryKind::Fact, "Green tea.");
        // Without an embedder a misspelling finds nothing.
        assert!(store.search("bicycel", 3).is_empty());
        let e: Arc<dyn Embedder> = Arc::new(HashedNgramEmbedder::default());
        store.set_embedder(Some(e));
        assert_eq!(store.embed_pending(1).unwrap(), 2);
        assert_eq!(store.embed_pending(8).unwrap(), 0); // computed once
        let hits = store.recall("bicycel", &RecallOptions::default());
        assert_eq!(hits[0].memory.id, "owns-a-bicycle");
        assert!(hits[0].cosine.is_some() && hits[0].bm25_rank.is_none());
        // A new memory is embedded on write.
        put(
            &store,
            "Plays chess",
            MemoryKind::Fact,
            "Plays chess online.",
        );
        assert_eq!(store.embed_pending(8).unwrap(), 0);
        // Another model id invalidates (recomputes) every vector; the old ones are collected.
        store.set_embedder(Some(Arc::new(Other(HashedNgramEmbedder::default()))));
        assert_eq!(store.embed_pending(8).unwrap(), 3);
        store
            .with_index(|ix| ix.gc_vectors(Some("other-model")))
            .unwrap();
        store.set_embedder(None);
        assert!(store.search("bicycel", 3).is_empty());
        assert!(store.vectors.read().unwrap().items.is_none());
        // Vectors persist across reopen.
        store.set_embedder(Some(Arc::new(Other(HashedNgramEmbedder::default()))));
        drop(store);
        let again = MemoryStore::open(&dir.path().join("m")).unwrap();
        again.set_embedder(Some(Arc::new(Other(HashedNgramEmbedder::default()))));
        assert_eq!(again.embed_pending(8).unwrap(), 0);
        assert_eq!(again.search("bicycel", 3)[0].0.id, "owns-a-bicycle");
    }

    #[test]
    fn episodes_rank_lower_unless_the_query_is_about_the_past() {
        let dir = TempDir::new();
        let store = MemoryStore::open(&dir.path().join("m")).unwrap();
        put(
            &store,
            "Kayak gear",
            MemoryKind::Fact,
            "Owns a kayak and a paddle.",
        );
        put(
            &store,
            "Kayak weekend",
            MemoryKind::Episode,
            "Talked about a kayak weekend in Halong.",
        );
        let plain = store.recall("kayak", &RecallOptions::default());
        assert_eq!(plain[0].memory.id, "kayak-gear");
        let past = store.recall(
            "what did we talk about last time, the kayak",
            &RecallOptions::default(),
        );
        assert_eq!(past[0].memory.id, "kayak-weekend");
        let forced = store.recall(
            "kayak",
            &RecallOptions {
                limit: 5,
                about_past: Some(true),
            },
        );
        assert_eq!(forced[0].memory.id, "kayak-weekend");
        // No keywords at all: newest episodes.
        let any = store.recall(
            "what did we talk about last week?",
            &RecallOptions::default(),
        );
        assert_eq!(any[0].memory.id, "kayak-weekend");
    }
}
