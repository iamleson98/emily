//! Shared foundation for Emily: configuration, well-known paths, secrets and assistant state.
#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod config;
pub mod cpu;
pub mod error;
pub mod lazy;
pub mod legacy;
pub mod paths;
pub mod secrets;
pub mod state;
pub mod usage;

pub use config::Config;
pub use error::CoreError;
pub use lazy::{LazyModel, Lease};
pub use state::AssistantState;
