//! `emily keys`: manage API keys in the Keychain.

use std::io::{BufRead, IsTerminal};

use anyhow::{Context, Result, bail};
use emily_core::config::{BUILTIN_PROVIDERS, Config, builtin_provider};
use emily_core::secrets::{self, EXTRA_SECRET_IDS, SecretSource};

use super::{Ctx, KeysCmd};

/// What the system's secret store is called, for messages.
#[cfg(target_os = "macos")]
const KEYSTORE_NAME: &str = "macOS Keychain";
/// What the system's secret store is called, for messages.
#[cfg(not(target_os = "macos"))]
const KEYSTORE_NAME: &str = "Windows Credential Manager";

/// One row of `emily keys list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyRow {
    /// Secret id (Keychain account).
    pub id: String,
    /// Environment variable that overrides the Keychain, if the id uses one.
    pub env_var: Option<String>,
}

/// Run a `keys` subcommand.
pub fn run(cmd: KeysCmd, ctx: &Ctx) -> Result<()> {
    match cmd {
        KeysCmd::Set { id } => set(&id),
        KeysCmd::List { show_masked } => list(ctx, show_masked),
        KeysCmd::Remove { id } => remove(&id),
    }
}

/// Is `id` usable as a Keychain account name?
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Every secret id Emily knows about, with its environment override: built-in providers, the
/// search keys, and any custom provider in `cfg` that names a `key_id`.
pub fn known_keys(cfg: Option<&Config>) -> Vec<KeyRow> {
    let mut rows: Vec<KeyRow> = Vec::new();
    let mut push = |id: String, env_var: Option<String>| {
        if !rows.iter().any(|r| r.id == id) {
            rows.push(KeyRow { id, env_var });
        }
    };
    for id in BUILTIN_PROVIDERS {
        if let Some(p) = builtin_provider(id)
            && p.key_id.is_some()
        {
            push((*id).to_owned(), p.key_env);
        }
    }
    for id in EXTRA_SECRET_IDS {
        push((*id).to_owned(), Some(secrets::default_env_var(id)));
    }
    if let Some(cfg) = cfg {
        for p in cfg.llm.providers.values() {
            if let Some(id) = &p.key_id {
                push(
                    id.clone(),
                    p.key_env
                        .clone()
                        .or_else(|| Some(secrets::default_env_var(id))),
                );
            }
        }
    }
    rows
}

fn set(id: &str) -> Result<()> {
    if !valid_id(id) {
        bail!("`{id}` is not a valid key id (use letters, digits, `-` and `_`)");
    }
    let value = read_secret(&format!("API key for {id}: "))?;
    if value.trim().is_empty() {
        bail!("no key entered; nothing stored");
    }
    secrets::set(id, &value).with_context(|| format!("could not store the key for `{id}`"))?;
    println!(
        "Stored the key for `{id}` in the {KEYSTORE_NAME} ({}).",
        secrets::mask(value.trim())
    );
    if !known_keys(None).iter().any(|r| r.id == id) {
        println!(
            "Note: `{id}` is not a built-in id; it only matters if a config provider uses it as `key_id`."
        );
    }
    Ok(())
}

/// Read a secret without echo from a terminal, or one line from a pipe.
pub fn read_secret(prompt: &str) -> Result<String> {
    if std::io::stdin().is_terminal() {
        rpassword::prompt_password(prompt).context("could not read the key")
    } else {
        let mut line = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut line)
            .context("could not read the key from stdin")?;
        Ok(line.trim().to_owned())
    }
}

fn list(ctx: &Ctx, show_masked: bool) -> Result<()> {
    // A broken config must not prevent listing the built-in ids.
    let cfg = ctx.load_config().ok();
    let rows = known_keys(cfg.as_ref());
    let width = rows.iter().map(|r| r.id.len()).max().unwrap_or(2).max(2);
    println!("{:<width$}  {:<10}  ENV VAR", "ID", "SOURCE");
    for row in &rows {
        let source = secrets::source(&row.id, row.env_var.as_deref());
        let label = match source {
            SecretSource::Env => "env",
            SecretSource::Keychain => "keychain",
            SecretSource::Missing => "missing",
        };
        let mut line = format!(
            "{:<width$}  {:<10}  {}",
            row.id,
            label,
            row.env_var.as_deref().unwrap_or("-")
        );
        if show_masked
            && source != SecretSource::Missing
            && let Ok(value) = secrets::resolve(&row.id, row.env_var.as_deref())
        {
            line.push_str("  ");
            line.push_str(&secrets::mask(&value));
        }
        println!("{line}");
    }
    println!("\nProviders such as ollama need no key. Set one with `emily keys set <ID>`.");
    Ok(())
}

fn remove(id: &str) -> Result<()> {
    if !valid_id(id) {
        bail!("`{id}` is not a valid key id");
    }
    secrets::delete(id).with_context(|| format!("could not remove the key for `{id}`"))?;
    println!("Removed `{id}` from the Keychain (environment variables are not affected).");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_validation() {
        assert!(valid_id("openai"));
        assert!(valid_id("my-llm_2"));
        assert!(!valid_id(""));
        assert!(!valid_id("has space"));
        assert!(!valid_id("a/b"));
    }

    #[test]
    fn known_keys_cover_providers_and_search() {
        let rows = known_keys(None);
        let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        for want in ["anthropic", "openai", "deepseek", "tavily", "brave"] {
            assert!(ids.contains(&want), "{want} missing from {ids:?}");
        }
        assert!(!ids.contains(&"ollama"), "ollama needs no key");
        let openai = rows.iter().find(|r| r.id == "openai").expect("openai");
        assert_eq!(openai.env_var.as_deref(), Some("OPENAI_API_KEY"));
    }

    #[test]
    fn custom_provider_keys_are_listed_once() {
        let cfg = Config::from_toml(
            r#"
            [llm.providers.lmstudio]
            kind = "openai_compatible"
            base_url = "http://localhost:1234/v1"
            key_id = "lmstudio"
            [llm.providers.again]
            kind = "openai_compatible"
            base_url = "http://localhost:1/v1"
            key_id = "openai"
            "#,
        )
        .expect("config");
        let rows = known_keys(Some(&cfg));
        assert_eq!(rows.iter().filter(|r| r.id == "lmstudio").count(), 1);
        assert_eq!(rows.iter().filter(|r| r.id == "openai").count(), 1);
    }
}
