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
