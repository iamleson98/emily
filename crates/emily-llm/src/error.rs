//! LLM errors.

/// Errors from LLM providers.
#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    /// Config or key resolution failed.
    #[error(transparent)]
    Core(#[from] emily_core::CoreError),
    /// Invalid provider configuration.
    #[error("provider config: {0}")]
    Config(String),
    /// Network / transport failure.
    #[error("network error: {0}")]
    Http(#[from] reqwest::Error),
    /// The provider returned a non-success status.
    #[error("{provider} returned HTTP {status}: {message}")]
    Api {
        /// Provider id.
        provider: String,
        /// HTTP status code.
        status: u16,
        /// Error message extracted from the body (truncated).
        message: String,
    },
    /// Authentication failed (401/403). Not retried.
    #[error("{provider} rejected the API key (HTTP {status}); run `emily keys set {provider}`")]
    Auth {
        /// Provider id.
        provider: String,
        /// HTTP status code.
        status: u16,
    },
    /// No first event arrived before the configured first-event deadline (covers connecting,
    /// response headers and the first stream event). Not retried here: the caller decides.
    #[error("{provider} did not start answering in time")]
    Timeout {
        /// Provider id.
        provider: String,
    },
    /// The stream or body did not match the expected protocol.
    #[error("protocol error: {0}")]
    Protocol(String),
}

impl LlmError {
    /// Whether retrying the same request may succeed.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Http(e) => e.is_timeout() || e.is_connect() || e.is_request(),
            Self::Api { status, .. } => matches!(status, 408 | 409 | 429 | 500..=599),
            _ => false,
        }
    }
}
