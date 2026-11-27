//! A retrieval evaluation: a fixed set of English memories and questions with expected ids,
//! scored as recall@3 and MRR. Used to compare BM25-only against hybrid retrieval with a given
//! embedder, so a real model can be measured the same way as the deterministic test embedder.
//!
//! The fixture (`eval/memory_eval.json`) is materialized as markdown files in a directory and
//! opened with [`MemoryStore::open`], so the evaluation also exercises the file-to-index path.

use std::collections::BTreeMap;
use std::path::Path;

use chrono::{Duration, Utc};
use serde::Deserialize;

use crate::error::MemoryError;
use crate::frontmatter::memory_to_markdown;
use crate::model::{Lifecycle, Memory, MemoryKind};
use crate::retrieval::RecallOptions;
use crate::store::MemoryStore;

/// One memory of the fixture.
#[derive(Debug, Clone, Deserialize)]
pub struct FixtureMemory {
    /// File stem / id.
    pub id: String,
    /// Kind name.
    pub kind: String,
    /// Title.
    pub title: String,
    /// Body.
    pub content: String,
    /// Age in days (for episodes); defaults to 30.
    #[serde(default)]
    pub days_ago: Option<i64>,
    /// Marks the memory retired (it must never be returned).
    #[serde(default)]
    pub retired: bool,
}

/// One question.
#[derive(Debug, Clone, Deserialize)]
pub struct FixtureQuery {
    /// `keyword`, `paraphrase`, `past` or `none`.
    pub category: String,
    /// The question text.
    pub query: String,
    /// Ids of acceptable answers; empty means nothing should be returned.
    pub expect: Vec<String>,
}

/// The whole fixture.
#[derive(Debug, Clone, Deserialize)]
pub struct Fixture {
    /// Memories to load.
    pub memories: Vec<FixtureMemory>,
    /// Questions to ask.
    pub queries: Vec<FixtureQuery>,
}

impl Fixture {
    /// The fixture shipped with the crate.
    pub fn builtin() -> Self {
        serde_json::from_str(include_str!("../eval/memory_eval.json")).unwrap_or(Self {
            memories: Vec::new(),
            queries: Vec::new(),
        })
    }

    /// Write the memories as markdown files into `dir` (created if needed).
    pub fn materialize(&self, dir: &Path) -> Result<(), MemoryError> {
        std::fs::create_dir_all(dir).map_err(|e| MemoryError::io(dir, e))?;
        let now = Utc::now();
        for m in &self.memories {
            let at = now - Duration::days(m.days_ago.unwrap_or(30));
            let memory = Memory {
                id: m.id.clone(),
                title: m.title.clone(),
                kind: MemoryKind::parse(&m.kind).unwrap_or(MemoryKind::Fact),
                content: m.content.clone(),
                pinned: false,
                created: at,
                updated: at,
                life: Lifecycle {
                    retired: m.retired.then_some(now),
                    ..Lifecycle::default()
                },
            };
            let path = dir.join(format!("{}.md", m.id));
            std::fs::write(&path, memory_to_markdown(&memory))
                .map_err(|e| MemoryError::io(&path, e))?;
        }
        Ok(())
    }
}

/// Scores for a group of questions.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Metrics {
    /// Number of questions.
    pub n: usize,
    /// Fraction with an expected id in the top 3.
    pub recall_at_3: f32,
    /// Mean reciprocal rank of the first expected id (0 when absent from the top 10).
    pub mrr: f32,
}

/// Evaluation result.
#[derive(Debug, Clone, Default)]
pub struct EvalReport {
    /// Over all questions that have expected ids.
    pub overall: Metrics,
    /// Per category (without `none`).
    pub by_category: BTreeMap<String, Metrics>,
    /// Fraction of `none` questions that correctly returned nothing.
    pub null_precision: f32,
    /// Questions that missed the top 3: `(query, got top ids)`.
    pub misses: Vec<(String, Vec<String>)>,
}

impl std::fmt::Display for EvalReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let row = |f: &mut std::fmt::Formatter<'_>, name: &str, m: &Metrics| {
            writeln!(
                f,
                "  {name:<11} n={:<3} recall@3={:.3}  MRR={:.3}",
                m.n, m.recall_at_3, m.mrr
            )
        };
        row(f, "overall", &self.overall)?;
        for (k, m) in &self.by_category {
            row(f, k, m)?;
        }
        writeln!(
            f,
            "  none        correctly empty={:.3}",
            self.null_precision
        )
    }
}

/// Ask every fixture question of `store` and score the answers.
pub fn evaluate(store: &MemoryStore, fixture: &Fixture) -> EvalReport {
    let mut sums: BTreeMap<String, (usize, f32, f32)> = BTreeMap::new();
    let (mut all_n, mut all_hit, mut all_rr) = (0usize, 0.0f32, 0.0f32);
    let (mut none_n, mut none_ok) = (0usize, 0usize);
    let mut misses = Vec::new();
    for q in &fixture.queries {
        let hits = store.recall(
            &q.query,
            &RecallOptions {
                limit: 10,
                about_past: None,
            },
        );
        let ids: Vec<String> = hits.iter().map(|h| h.memory.id.clone()).collect();
        if q.expect.is_empty() {
            none_n += 1;
            none_ok += usize::from(ids.is_empty());
            if !ids.is_empty() {
                misses.push((q.query.clone(), ids.into_iter().take(3).collect()));
            }
            continue;
        }
        let rank = ids
            .iter()
            .position(|id| q.expect.contains(id))
            .map(|p| p + 1);
        let hit = f32::from(u8::from(rank.is_some_and(|r| r <= 3)));
        let rr = rank.map_or(0.0, |r| 1.0 / r as f32);
        let e = sums.entry(q.category.clone()).or_default();
        e.0 += 1;
        e.1 += hit;
        e.2 += rr;
        all_n += 1;
        all_hit += hit;
        all_rr += rr;
        if hit == 0.0 {
            misses.push((q.query.clone(), ids.into_iter().take(3).collect()));
        }
    }
    let m = |n: usize, hit: f32, rr: f32| Metrics {
        n,
        recall_at_3: if n == 0 { 0.0 } else { hit / n as f32 },
        mrr: if n == 0 { 0.0 } else { rr / n as f32 },
    };
    EvalReport {
        overall: m(all_n, all_hit, all_rr),
        by_category: sums
            .into_iter()
            .map(|(k, (n, h, r))| (k, m(n, h, r)))
            .collect(),
        null_precision: if none_n == 0 {
            1.0
        } else {
            none_ok as f32 / none_n as f32
        },
        misses,
    }
}
