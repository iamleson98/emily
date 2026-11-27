//! Error type for the agent crate.

/// Errors from the agent loop, tools and MCP integration.
#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    /// The model provider failed.
    #[error(transparent)]
    Llm(#[from] javis_llm::LlmError),
    /// The memory store or conversation log failed.
    #[error(transparent)]
    Memory(#[from] javis_memory::MemoryError),
    /// Configuration was invalid or incomplete.
    #[error(transparent)]
    Core(#[from] javis_core::CoreError),
    /// A tool failed; the message is shown to the model.
    #[error("{0}")]
    Tool(String),
    /// The operation was cancelled by the user.
    #[error("cancelled")]
    Cancelled,
    /// A filesystem or process operation failed.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl AgentError {
    /// Shorthand for [`AgentError::Tool`].
    pub fn tool(message: impl Into<String>) -> Self {
        Self::Tool(message.into())
    }
}
