//! API keys: environment variables override the macOS Keychain.
//!
//! Keys are stored under Keychain service [`SERVICE`] with the account set to the secret id
//! (normally the provider id: `anthropic`, `openai`, `tavily`, …). They never touch the config
//! file or logs.

use crate::error::CoreError;

/// Keychain service name.
pub const SERVICE: &str = "javis";

/// Well-known secret ids that are not LLM providers.
pub const EXTRA_SECRET_IDS: &[&str] = &["tavily", "brave", "finnhub"];

/// Conventional environment variable for a secret id: `openai` → `OPENAI_API_KEY`.
pub fn default_env_var(id: &str) -> String {
    format!("{}_API_KEY", id.to_ascii_uppercase().replace('-', "_"))
}

fn entry(id: &str) -> Result<keyring::Entry, CoreError> {
    keyring::Entry::new(SERVICE, id).map_err(|e| CoreError::Keychain(e.to_string()))
}

/// Store a secret in the Keychain, replacing any existing value.
pub fn set(id: &str, value: &str) -> Result<(), CoreError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(CoreError::Invalid("refusing to store an empty key".into()));
    }
    entry(id)?
        .set_password(value)
        .map_err(|e| CoreError::Keychain(e.to_string()))
}

/// Remove a secret. Removing a missing secret is not an error.
pub fn delete(id: &str) -> Result<(), CoreError> {
    match entry(id)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(CoreError::Keychain(e.to_string())),
    }
}

/// Read a secret from the Keychain only. `Ok(None)` when absent.
pub fn get_stored(id: &str) -> Result<Option<String>, CoreError> {
    match entry(id)?.get_password() {
        Ok(v) => Ok(Some(v)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(CoreError::Keychain(e.to_string())),
    }
}

/// Resolve a secret: `env_var` (if set and non-empty) wins, then the Keychain.
/// `env_var = None` uses [`default_env_var`].
pub fn resolve(id: &str, env_var: Option<&str>) -> Result<String, CoreError> {
    let env_name = env_var
        .map(str::to_owned)
        .unwrap_or_else(|| default_env_var(id));
    if let Ok(v) = std::env::var(&env_name)
        && !v.trim().is_empty()
    {
        return Ok(v.trim().to_owned());
    }
    get_stored(id)?.ok_or(CoreError::MissingKey {
        id: id.to_owned(),
        env: env_name,
    })
}

/// Where a secret currently comes from, for `javis keys list` / `javis doctor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretSource {
    /// Set via environment variable.
    Env,
    /// Stored in the Keychain.
    Keychain,
    /// Not available.
    Missing,
}

/// Report where a secret would be resolved from without exposing it.
pub fn source(id: &str, env_var: Option<&str>) -> SecretSource {
    let env_name = env_var
        .map(str::to_owned)
        .unwrap_or_else(|| default_env_var(id));
    if std::env::var(&env_name).is_ok_and(|v| !v.trim().is_empty()) {
        return SecretSource::Env;
    }
    match get_stored(id) {
        Ok(Some(_)) => SecretSource::Keychain,
        _ => SecretSource::Missing,
    }
}

/// Mask a secret for display: `sk-ab…wxyz`.
pub fn mask(secret: &str) -> String {
    let chars: Vec<char> = secret.chars().collect();
    if chars.len() <= 10 {
        return "•".repeat(chars.len().max(4));
    }
    let head: String = chars[..5].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_var_names() {
        assert_eq!(default_env_var("openai"), "OPENAI_API_KEY");
        assert_eq!(default_env_var("my-llm"), "MY_LLM_API_KEY");
    }

    #[test]
    fn masking() {
        assert_eq!(mask("short"), "•••••");
        assert_eq!(mask("sk-ant-1234567890abcd"), "sk-an…abcd");
    }
}
