//! Error type for the memory crate.

use std::path::PathBuf;

/// Errors from the memory store, conversation log and consolidation.
#[derive(Debug, thiserror::Error)]
pub enum MemoryError {
    /// A filesystem operation failed.
    #[error("memory I/O error at {path}: {source}")]
    Io {
        /// Path involved.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
    /// The memory title was empty after trimming.
    #[error("memory title is empty")]
    EmptyTitle,
    /// The memory content was empty after trimming.
    #[error("memory content is empty")]
    EmptyContent,
    /// The memory looks like it contains a secret (API key, token) and was refused.
    #[error("memory looks like it contains a secret and was not saved")]
    LooksSecret,
    /// An update referred to a memory id that does not exist.
    #[error("no memory with id `{0}`")]
    NotFound(String),
    /// A conversation-log record could not be encoded.
    #[error("could not encode record: {0}")]
    Encode(#[from] serde_json::Error),
    /// The derived SQLite index failed. The index is a cache, so callers log this and carry on.
    #[error("memory index error: {0}")]
    Index(String),
    /// The consolidation model call failed.
    #[error("consolidation model call failed: {0}")]
    Llm(#[from] javis_llm::LlmError),
    /// The consolidation model did not return usable JSON.
    #[error("consolidation response was not valid JSON: {0}")]
    InvalidResponse(String),
}

impl From<rusqlite::Error> for MemoryError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Index(e.to_string())
    }
}

impl MemoryError {
    pub(crate) fn io(path: &std::path::Path, source: std::io::Error) -> Self {
        Self::Io {
            path: path.to_path_buf(),
            source,
        }
    }
}
