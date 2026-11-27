//! Errors for `javis-core`.

use std::path::PathBuf;

/// Errors from configuration, paths and secrets.
#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    /// Filesystem error at a path.
    #[error("{path}: {source}")]
    Io {
        /// Path involved.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
    /// TOML could not be parsed.
    #[error("invalid config {path}: {message}")]
    ConfigParse {
        /// File path (empty when parsing a string).
        path: PathBuf,
        /// Parser message.
        message: String,
    },
    /// Config parsed but is semantically invalid.
    #[error("invalid config: {0}")]
    Invalid(String),
    /// The home directory could not be determined.
    #[error("could not determine the home directory")]
    NoHome,
    /// Keychain access failed.
    #[error("keychain error: {0}")]
    Keychain(String),
    /// No API key is stored for this id.
    #[error("no API key for `{id}`; run `javis keys set {id}` or set ${env}")]
    MissingKey {
        /// Secret id.
        id: String,
        /// Env var that could provide it.
        env: String,
    },
}
