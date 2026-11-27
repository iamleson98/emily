//! Retrieval eval: BM25-only versus hybrid with the deterministic test embedder.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Run `cargo test -p javis-memory --test eval -- --nocapture` to see the numbers.

use std::sync::Arc;

use javis_memory::MemoryStore;
use javis_memory::embed::HashedNgramEmbedder;
use javis_memory::eval::{Fixture, evaluate};

struct Dir(std::path::PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn bm25_versus_hybrid() {
    let fixture = Fixture::builtin();
    assert!(fixture.memories.len() >= 35 && fixture.queries.len() >= 35);
    let dir = Dir(std::env::temp_dir().join(format!("javis-memory-eval-{}", std::process::id())));
    fixture.materialize(&dir.0).unwrap();
    let store = MemoryStore::open(&dir.0).unwrap();

    let bm25 = evaluate(&store, &fixture);
    println!("BM25 only:\n{bm25}");

    store.set_embedder(Some(Arc::new(HashedNgramEmbedder::default())));
    let embedded = store.embed_pending(64).unwrap();
    assert_eq!(embedded, fixture.memories.len());
    let hybrid = evaluate(&store, &fixture);
    println!("Hybrid (test embedder):\n{hybrid}");
    for (q, got) in &hybrid.misses {
        println!("  hybrid miss: {q:?} -> {got:?}");
    }

    // The retired memory must never surface, in either mode.
    assert!(
        !bm25
            .misses
            .iter()
            .any(|(_, got)| got.contains(&"old-website".to_string()))
    );
    // Regression floors (the test embedder only knows spelling, not meaning).
    assert!(bm25.overall.recall_at_3 >= 0.55, "{bm25}");
    assert!(
        hybrid.overall.recall_at_3 >= bm25.overall.recall_at_3 - 0.02,
        "{hybrid}"
    );
    assert!(hybrid.overall.mrr >= bm25.overall.mrr - 0.02, "{hybrid}");
    assert!(bm25.null_precision >= 0.8 && hybrid.null_precision >= 0.8);

    // Unloading the embedder returns to BM25-only behaviour.
    store.set_embedder(None);
    assert_eq!(evaluate(&store, &fixture).overall, bm25.overall);
}

/// With the real model: needs `--features embeddings` and the model files under the models
/// directory (`javis models download all-MiniLM-L6-v2`); skipped (passes) otherwise.
#[cfg(feature = "embeddings")]
mod minilm {
    use super::*;
    use javis_memory::embed::{EmbedKind, Embedder, dot};
    use javis_memory::text::passage_text;

    /// The real model with swept thresholds.
    struct Tuned(Arc<dyn Embedder>, f32, f32);
    impl Embedder for Tuned {
        fn dim(&self) -> usize {
            self.0.dim()
        }
        fn embed(
            &self,
            t: &[&str],
            k: EmbedKind,
        ) -> Result<Vec<Vec<f32>>, javis_memory::MemoryError> {
            self.0.embed(t, k)
        }
        fn model_id(&self) -> &str {
            self.0.model_id()
        }
        fn min_similarity(&self) -> f32 {
            self.1
        }
        fn duplicate_similarity(&self) -> f32 {
            self.2
        }
    }

    fn summary(label: &str, r: &javis_memory::eval::EvalReport) {
        let c = |k: &str| r.by_category.get(k).map_or(0.0, |m| m.recall_at_3);
        println!(
            "{label:<22} overall R@3={:.3} MRR={:.3} | keyword={:.3} paraphrase={:.3} past={:.3} | none-ok={:.3}",
            r.overall.recall_at_3,
            r.overall.mrr,
            c("keyword"),
            c("paraphrase"),
            c("past"),
            r.null_precision
        );
    }

    #[test]
    fn bm25_versus_hybrid_minilm() {
        let Ok(models) = javis_core::paths::models_dir() else {
            return;
        };
        let Some(model) = javis_memory::load_embedder(&models) else {
            println!("MiniLM files not found under {}: skipped", models.display());
            return;
        };
        let fixture = Fixture::builtin();
        let dir =
            Dir(std::env::temp_dir().join(format!("javis-minilm-eval-{}", std::process::id())));
        fixture.materialize(&dir.0).unwrap();
        let store = MemoryStore::open(&dir.0).unwrap();
        let bm25 = evaluate(&store, &fixture);
        println!("\nBM25 only:\n{bm25}");

        store.set_embedder(Some(model.clone()));
        assert_eq!(store.embed_pending(32).unwrap(), fixture.memories.len());
        let hybrid = evaluate(&store, &fixture);
        println!(
            "Hybrid MiniLM (min_similarity={}):\n{hybrid}",
            model.min_similarity()
        );
        for (q, got) in &hybrid.misses {
            println!("  hybrid miss: {q:?} -> {got:?}");
        }

        println!("\nmin_similarity sweep (hybrid):");
        summary("BM25 only", &bm25);
        for min in [0.10, 0.15, 0.20, 0.25, 0.30, 0.35, 0.40, 0.45, 0.50] {
            store.set_embedder(Some(Arc::new(Tuned(model.clone(), min, 0.90))));
            summary(&format!("hybrid min={min:.2}"), &evaluate(&store, &fixture));
        }

        // Duplicate threshold: scores of same-fact paraphrases versus different facts.
        let p = |t: &str, c: &str| passage_text(t, c);
        let same = [
            (
                p("Prefers English replies", "Wants answers in English."),
                p("Prefers replies in English", "Wants answers in English."),
            ),
            (
                p("Prefers English replies", "Wants answers in English."),
                p(
                    "Prefers replies in English",
                    "Likes replies written in English.",
                ),
            ),
            (
                p("Prefers English replies", ""),
                p("Prefers replies in English", ""),
            ),
            (
                p("Drinks flat white", "Orders a flat white every morning."),
                p(
                    "Likes flat whites",
                    "Gets a flat white each morning from the cafe.",
                ),
            ),
            (
                p("Allergic to peanuts", "Has a serious peanut allergy."),
                p(
                    "Has a peanut allergy",
                    "Serious allergy to peanuts; carries an EpiPen.",
                ),
            ),
        ];
        let diff = [
            (
                p("Prefers English replies", "Wants answers in English."),
                p("Prefers Celsius", "Wants temperatures in Celsius."),
            ),
            (
                p("Prefers English replies", "Wants answers in English."),
                p(
                    "Likes short answers",
                    "Prefers brief, concise spoken answers.",
                ),
            ),
            (
                p("Drinks flat white", "Orders a flat white every morning."),
                p("Allergic to peanuts", "Has a serious peanut allergy."),
            ),
            (
                p("Lives in Da Nang", "Lives in Da Nang, Vietnam."),
                p("Sister Lan is a doctor", "Lan is a pediatrician in Hue."),
            ),
            (
                p("Likes short answers", "Prefers brief answers."),
                p(
                    "Likes long detailed answers",
                    "Prefers thorough, detailed explanations.",
                ),
            ),
            (
                p("Prefers Celsius", "Wants temperatures in Celsius."),
                p("Prefers Fahrenheit", "Wants temperatures in Fahrenheit."),
            ),
        ];
        let score = |a: &str, b: &str| {
            let v = model.embed(&[a, b], EmbedKind::Passage).unwrap();
            dot(&v[0], &v[1])
        };
        println!("\nsame-fact pairs:");
        let mut same_min = f32::MAX;
        for (a, b) in &same {
            let s = score(a, b);
            same_min = same_min.min(s);
            println!("  {s:.3}  {a:?} ~ {b:?}");
        }
        println!("different-fact pairs:");
        let mut diff_max = f32::MIN;
        for (a, b) in &diff {
            let s = score(a, b);
            diff_max = diff_max.max(s);
            println!("  {s:.3}  {a:?} ~ {b:?}");
        }
        println!(
            "same min={same_min:.3}, different max={diff_max:.3}, duplicate_similarity={}",
            model.duplicate_similarity()
        );
        assert!(diff_max < model.duplicate_similarity());
        let user_pair = score(&same[0].0, &same[0].1);
        assert!(user_pair >= model.duplicate_similarity(), "{user_pair}");

        // Final numbers at the shipped threshold.
        store.set_embedder(Some(model.clone()));
        let hybrid = evaluate(&store, &fixture);
        assert!(hybrid.overall.recall_at_3 >= bm25.overall.recall_at_3);
        assert!(hybrid.null_precision >= bm25.null_precision);
    }
}
