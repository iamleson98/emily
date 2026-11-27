//! Long-term memory for Javis: a markdown-file memory store with BM25 recall, an append-only
//! conversation log, and LLM-driven consolidation of finished sessions into durable memories.
#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod bm25;
pub mod consolidate;
pub mod error;
pub mod frontmatter;
pub mod log;
pub mod model;
pub mod store;

#[cfg(test)]
mod testutil;

pub use consolidate::{ConsolidationReport, consolidate};
pub use error::MemoryError;
pub use log::{ConversationLog, TurnRecord};
pub use model::{Memory, MemoryDraft, MemoryKind};
pub use store::MemoryStore;
