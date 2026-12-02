//! Long-term memory for Emily: markdown files as the source of truth, a derived SQLite index
//! (FTS5 BM25 plus optional embeddings fused with RRF), an append-only conversation log, LLM
//! consolidation of finished sessions into facts and episodes, and a weekly tidy pass.
#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod bm25;
pub mod consolidate;
pub mod embed;
pub mod error;
pub mod eval;
pub mod frontmatter;
pub mod index;
pub mod log;
pub mod minilm;
pub mod model;
pub mod retrieval;
pub mod store;
pub mod text;
pub mod tidy;

#[cfg(test)]
mod testutil;

pub use consolidate::{ConsolidationReport, consolidate, consolidate_with, extraction_effort};
pub use embed::{EmbedKind, Embedder, HashedNgramEmbedder};
pub use error::MemoryError;
pub use log::{ConversationLog, TurnRecord};
#[cfg(feature = "embeddings")]
pub use minilm::MiniLmEmbedder;
pub use minilm::load_embedder;
pub use model::{Lifecycle, Memory, MemoryDraft, MemoryKind};
pub use retrieval::{Hit, RecallOptions};
pub use store::{MemoryStore, Outcome};
