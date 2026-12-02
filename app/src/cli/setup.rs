//! `emily setup`: the interactive first-run wizard (plain terminal prompts).

use std::io::{BufRead, Write};

use anyhow::{Context, Result, bail};
use emily_core::Config;
use emily_core::config::{ProfileConfig, SearchProvider, builtin_provider};
use emily_core::secrets::{self, SecretSource};

use super::{Ctx, doctor, keys, models};
use crate::errors::provider_name;

/// Providers offered by the wizard: id, suggested fast model, suggested smart model.
/// `xai` and `mistral` have no suggestion; the wizard asks for a model name.
pub const PROVIDERS: &[(&str, Option<&str>, Option<&str>)] = &[
    ("deepseek", Some("deepseek-flash"), Some("deepseek-v4-pro")),
    (
        "anthropic",
        Some("claude-haiku-5-5"),
        Some("claude-sonnet-5-5"),
    ),
    ("openai", Some("gpt-5-mini"), Some("gpt-5")),
    (
        "gemini",
        Some("gemini-flash-latest"),
        Some("gemini-pro-latest"),
    ),
    (
        "groq",
        Some("openai/gpt-oss-120b"),
        Some("openai/gpt-oss-120b"),
    ),
    (
        "openrouter",
        Some("openrouter/free"),
        Some("openrouter/auto"),
    ),
    ("meta", Some("muse-spark-1.3"), Some("muse-spark-1.3")),
    ("ollama", Some("qwen3:8b"), Some("qwen3:8b")),
    ("xai", None, None),
    ("mistral", None, None),
];

/// Suggested `(fast, smart)` models for a provider.
pub fn suggested_models(provider: &str) -> (Option<&'static str>, Option<&'static str>) {
    PROVIDERS
        .iter()
        .find(|(id, _, _)| *id == provider)
        .map_or((None, None), |(_, fast, smart)| (*fast, *smart))
}

/// What the user chose in the wizard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choices {
    /// Provider for conversation.
    pub fast_provider: String,
    /// Model for conversation.
    pub fast_model: String,
    /// Provider for heavy work.
    pub smart_provider: String,
    /// Model for heavy work.
    pub smart_model: String,
    /// Web search backend.
    pub web_search: SearchProvider,
    /// Home location for weather (may be empty).
    pub home_location: String,
    /// Spoken languages; empty = auto-detect.
    pub languages: Vec<String>,
}

fn set_profile(cfg: &mut Config, name: &str, provider: &str, model: &str) {
    let fallback = ProfileConfig {
        provider: provider.to_owned(),
        model: model.to_owned(),
        max_tokens: 1024,
        temperature: None,
        reasoning_effort: None,
        tools: true,
        context_tokens: emily_core::config::DEFAULT_CONTEXT_TOKENS,
        document_max_tokens: None,
    };
    let profile = cfg.llm.profiles.entry(name.to_owned()).or_insert(fallback);
    if profile.provider != provider {
        // Effort levels are provider specific; do not carry DeepSeek's to another service.
        profile.reasoning_effort = None;
    }
    profile.provider = provider.to_owned();
    profile.model = model.to_owned();
}

/// Apply the wizard's answers to a config, keeping everything else (token limits, MCP servers,
/// hotkey, ...). The result is validated.
pub fn apply_choices(cfg: &mut Config, choices: &Choices) -> Result<()> {
    let (fast, smart) = (cfg.llm.fast_profile.clone(), cfg.llm.smart_profile.clone());
    set_profile(cfg, &fast, &choices.fast_provider, &choices.fast_model);
    set_profile(cfg, &smart, &choices.smart_provider, &choices.smart_model);
    cfg.tools.web_search = choices.web_search;
    cfg.agent.home_location = choices.home_location.trim().to_owned();
    cfg.stt.languages = choices.languages.clone();
    cfg.validate()
        .context("those choices produce an invalid config")?;
    Ok(())
}

/// Resolve a menu answer: a 1-based number, an option name, or empty for the default.
pub fn parse_selection(input: &str, options: &[&str], default: usize) -> Option<usize> {
    let input = input.trim();
    if input.is_empty() {
        return Some(default);
    }
    if let Ok(n) = input.parse::<usize>() {
        return (1..=options.len()).contains(&n).then(|| n - 1);
    }
    options.iter().position(|o| o.eq_ignore_ascii_case(input))
}

/// Parse the language answer: `auto`, or one or more comma-separated ISO-639-1 codes.
pub fn parse_languages(input: &str) -> Result<Vec<String>> {
    let input = input.trim();
    if input.is_empty() || input.eq_ignore_ascii_case("auto") {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for part in input
        .split([',', ' '])
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        let code = part.to_ascii_lowercase();
        if code.len() != 2 || !code.chars().all(|c| c.is_ascii_lowercase()) {
            bail!(
                "`{part}` is not a two-letter language code such as `en` or `fr` (or use `auto`)"
            );
        }
        if !out.contains(&code) {
            out.push(code);
        }
    }
    Ok(out)
}

/// Terminal question-asking.
struct Prompter;

impl Prompter {
    /// Ask a question; an empty answer yields `default`.
    fn ask(&mut self, question: &str, default: Option<&str>) -> Result<String> {
        match default {
            Some(d) if !d.is_empty() => print!("{question} [{d}]: "),
            _ => print!("{question}: "),
        }
        std::io::stdout()
            .flush()
            .context("could not write to the terminal")?;
        let mut line = String::new();
        let read = std::io::stdin()
            .lock()
            .read_line(&mut line)
            .context("could not read your answer")?;
        if read == 0 {
            bail!("input closed before setup finished");
        }
        let answer = line.trim();
        Ok(if answer.is_empty() {
            default.unwrap_or_default().to_owned()
        } else {
            answer.to_owned()
        })
    }

    fn confirm(&mut self, question: &str, default_yes: bool) -> Result<bool> {
        let hint = if default_yes { "Y/n" } else { "y/N" };
        let answer = self.ask(&format!("{question} [{hint}]"), None)?;
        Ok(match answer.to_ascii_lowercase().as_str() {
            "" => default_yes,
            "y" | "yes" => true,
            _ => false,
        })
    }

    fn choose(&mut self, question: &str, options: &[&str], default: usize) -> Result<usize> {
        for (i, option) in options.iter().enumerate() {
            println!(
                "  {}) {option}{}",
                i + 1,
                if i == default { " (default)" } else { "" }
            );
        }
        loop {
            let answer = self.ask(question, None)?;
            match parse_selection(&answer, options, default) {
                Some(i) => return Ok(i),
                None => println!("Please enter a number from 1 to {}.", options.len()),
            }
        }
    }
}

/// Offer to store a key unless it is already available. Returns whether a key is now present.
fn ensure_key(id: &str, env_var: Option<&str>, what: &str) -> Result<bool> {
    match secrets::source(id, env_var) {
        SecretSource::Env => {
            println!("  {what}: key found in the environment.");
            return Ok(true);
        }
        SecretSource::Keychain => {
            println!("  {what}: key already stored in the Keychain.");
            return Ok(true);
        }
        SecretSource::Missing => {}
    }
    let value = keys::read_secret(&format!(
        "  Paste your {what} API key (hidden; Enter to skip): "
    ))?;
    if value.trim().is_empty() {
        println!("  Skipped. Add it later with `emily keys set {id}`.");
        return Ok(false);
    }
    secrets::set(id, &value).with_context(|| format!("could not store the key for `{id}`"))?;
    println!(
        "  Stored in the Keychain ({}).",
        secrets::mask(value.trim())
    );
    Ok(true)
}

fn ask_provider(prompter: &mut Prompter, heading: &str, default_provider: &str) -> Result<String> {
    println!("\n{heading}");
    let ids: Vec<&str> = PROVIDERS.iter().map(|(id, _, _)| *id).collect();
    let labels: Vec<String> = ids.iter().map(|id| provider_name(id)).collect();
    let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    let default = ids
        .iter()
        .position(|id| *id == default_provider)
        .unwrap_or(0);
    let choice = prompter.choose("Provider", &label_refs, default)?;
    Ok(ids[choice].to_owned())
}

fn ask_model(prompter: &mut Prompter, provider: &str, suggestion: Option<&str>) -> Result<String> {
    loop {
        let model = prompter.ask(
            &format!("Model for {}", provider_name(provider)),
            suggestion,
        )?;
        if !model.trim().is_empty() {
            return Ok(model.trim().to_owned());
        }
        println!("A model name is required for this provider.");
    }
}

fn provider_key(provider: &str) -> Result<()> {
    if let Some(cfg) = builtin_provider(provider)
        && let Some(id) = &cfg.key_id
    {
        ensure_key(id, cfg.key_env.as_deref(), &provider_name(provider))?;
    }
    Ok(())
}

/// Run the wizard.
pub async fn run(ctx: &Ctx) -> Result<()> {
    let mut cfg = if ctx.config_path.exists() {
        ctx.load_config()?
    } else {
        Config::default()
    };
    let mut prompter = Prompter;

    println!("Emily setup. Press Enter to accept the suggestion in [brackets].");
    if ctx.config_path.exists()
        && !prompter.confirm(
            &format!(
                "\n{} exists. Update it (other settings are kept)?",
                ctx.config_path.display()
            ),
            true,
        )?
    {
        println!("Nothing changed.");
        return Ok(());
    }

    // 1. The model Emily talks to.
    let current_fast = cfg
        .llm
        .profile(&cfg.llm.fast_profile)
        .map(|p| p.provider.clone())
        .unwrap_or_else(|_| "deepseek".into());
    let fast_provider = ask_provider(
        &mut prompter,
        "1. Conversation model (fast and cheap; Emily talks with this one)",
        &current_fast,
    )?;
    let (fast_suggest, smart_suggest) = suggested_models(&fast_provider);
    let fast_model = ask_model(&mut prompter, &fast_provider, fast_suggest)?;
    provider_key(&fast_provider)?;

    // 2. The model for heavy work.
    println!("\n2. Heavy-work model (code, documents, long reasoning; used rarely)");
    let same = prompter.confirm(
        &format!("Use {} for this too?", provider_name(&fast_provider)),
        true,
    )?;
    let smart_provider = if same {
        fast_provider.clone()
    } else {
        ask_provider(&mut prompter, "Heavy-work provider", &fast_provider)?
    };
    let smart_default = if smart_provider == fast_provider {
        smart_suggest.or(Some(fast_model.as_str()))
    } else {
        suggested_models(&smart_provider).1
    };
    let smart_model = ask_model(&mut prompter, &smart_provider, smart_default)?;
    if smart_provider != fast_provider {
        provider_key(&smart_provider)?;
    }

    // 3. Optional web search.
    println!("\n3. Web search (optional)");
    let search_options = ["duckduckgo (free, no key)", "tavily", "brave", "none"];
    let search_default = match cfg.tools.web_search {
        SearchProvider::DuckDuckGo => 0,
        SearchProvider::Tavily => 1,
        SearchProvider::Brave => 2,
        SearchProvider::None => 3,
    };
    let web_search = match prompter.choose("Search provider", &search_options, search_default)? {
        0 => SearchProvider::DuckDuckGo,
        1 => SearchProvider::Tavily,
        2 => SearchProvider::Brave,
        _ => SearchProvider::None,
    };
    match web_search {
        SearchProvider::Tavily => {
            ensure_key("tavily", None, "Tavily")?;
        }
        SearchProvider::Brave => {
            ensure_key("brave", None, "Brave Search")?;
        }
        SearchProvider::DuckDuckGo | SearchProvider::None => {}
    }

    // 4. Optional stock prices.
    println!("\n4. Stock prices (optional)");
    match secrets::source("finnhub", None) {
        SecretSource::Missing => {
            let key = keys::read_secret(
                "  Stock prices: paste a free Finnhub API key from https://finnhub.io/register (Enter to skip): ",
            )?;
            if key.trim().is_empty() {
                println!("  Skipped. Add it later with `emily keys set finnhub`.");
            } else {
                secrets::set("finnhub", &key).context("could not store the Finnhub key")?;
                println!("  Stored in the Keychain ({}).", secrets::mask(key.trim()));
            }
        }
        _ => println!("  A Finnhub key is already set."),
    }

    // 5. Location and language.
    println!("\n5. About you");
    let home_location = prompter.ask(
        "Home location for weather, e.g. \"London\" (Enter to skip)",
        Some(&cfg.agent.home_location),
    )?;
    let languages = loop {
        let current = if cfg.stt.languages.is_empty() {
            "auto".to_owned()
        } else {
            cfg.stt.languages.join(",")
        };
        let answer = prompter.ask(
            "Language you speak: en, another two-letter code like fr, or auto",
            Some(&current),
        )?;
        match parse_languages(&answer) {
            Ok(l) => break l,
            Err(e) => println!("{e}"),
        }
    };

    // 6. Save.
    let choices = Choices {
        fast_provider,
        fast_model,
        smart_provider,
        smart_model,
        web_search,
        home_location,
        languages,
    };
    apply_choices(&mut cfg, &choices)?;
    cfg.save_to(&ctx.config_path)
        .with_context(|| format!("could not write {}", ctx.config_path.display()))?;
    println!("\nSaved {}", ctx.config_path.display());

    // 7. Models.
    let ids = models::default_ids(&cfg);
    let dir = emily_core::paths::models_dir()?;
    let missing: Vec<String> = ids
        .into_iter()
        .filter(|id| {
            models::catalog()
                .iter()
                .find(|e| e.id == id)
                .is_some_and(|e| !models::is_installed(e, &dir))
        })
        .collect();
    if missing.is_empty() {
        println!("Speech models are already installed.");
    } else {
        let total: u64 = models::catalog()
            .iter()
            .filter(|e| missing.iter().any(|m| m == e.id))
            .map(|e| e.size_bytes)
            .sum();
        if prompter.confirm(
            &format!(
                "\nDownload speech models now ({})?",
                models::human_size(total)
            ),
            true,
        )? {
            models::download_all(&missing, &dir).await?;
        } else {
            println!("Later: `emily models download`.");
        }
    }

    // 8. Check everything.
    println!("\nChecking your setup:\n");
    let healthy = doctor::run(ctx).await?;
    if healthy {
        println!(
            "\nAll set. Start Emily with `emily` (menu bar) or try `emily listen` in the terminal."
        );
    } else {
        println!(
            "\nSetup saved, but some checks failed. Fix them using the hints above, then run `emily doctor` again."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choices() -> Choices {
        Choices {
            fast_provider: "groq".into(),
            fast_model: "openai/gpt-oss-120b".into(),
            smart_provider: "anthropic".into(),
            smart_model: "claude-sonnet-5-5".into(),
            web_search: SearchProvider::Tavily,
            home_location: "  Hanoi ".into(),
            languages: vec!["en".into(), "fr".into()],
        }
    }

    #[test]
    fn choices_are_applied_and_other_settings_kept() {
        let mut cfg = Config::default();
        cfg.hotkey.key = "Cmd+Shift+K".into();
        cfg.llm.profiles.get_mut("smart").expect("smart").max_tokens = 4321;
        apply_choices(&mut cfg, &choices()).expect("apply");

        let fast = &cfg.llm.profiles["fast"];
        assert_eq!(
            (fast.provider.as_str(), fast.model.as_str()),
            ("groq", "openai/gpt-oss-120b")
        );
        let smart = &cfg.llm.profiles["smart"];
        assert_eq!(
            (smart.provider.as_str(), smart.model.as_str()),
            ("anthropic", "claude-sonnet-5-5")
        );
        assert_eq!(smart.max_tokens, 4321, "token limits survive");
        assert_eq!(cfg.tools.web_search, SearchProvider::Tavily);
        assert_eq!(cfg.agent.home_location, "Hanoi");
        assert_eq!(cfg.stt.languages, vec!["en", "fr"]);
        assert_eq!(cfg.hotkey.key, "Cmd+Shift+K");
    }

    #[test]
    fn applied_config_roundtrips_through_a_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        let mut cfg = Config::default();
        apply_choices(&mut cfg, &choices()).expect("apply");
        cfg.save_to(&path).expect("save");
        assert_eq!(Config::load_from(&path).expect("load"), cfg);
    }

    #[test]
    fn unknown_providers_are_rejected_by_validation() {
        let mut cfg = Config::default();
        let mut bad = choices();
        bad.fast_provider = "nonesuch".into();
        assert!(apply_choices(&mut cfg, &bad).is_err());
    }

    #[test]
    fn auto_language_clears_the_restriction() {
        let mut cfg = Config::default();
        let mut c = choices();
        c.languages = Vec::new();
        apply_choices(&mut cfg, &c).expect("apply");
        assert!(cfg.stt.languages.is_empty());
    }

    #[test]
    fn suggested_models_follow_the_spec() {
        assert_eq!(
            suggested_models("deepseek"),
            (Some("deepseek-flash"), Some("deepseek-v4-pro"))
        );
        assert_eq!(suggested_models("anthropic").0, Some("claude-haiku-5-5"));
        assert_eq!(suggested_models("openai").0, Some("gpt-5-mini"));
        assert_eq!(suggested_models("gemini").0, Some("gemini-flash-latest"));
        assert_eq!(suggested_models("groq").0, Some("openai/gpt-oss-120b"));
        assert_eq!(suggested_models("openrouter").0, Some("openrouter/free"));
        assert_eq!(suggested_models("meta").0, Some("muse-spark-1.3"));
        assert_eq!(suggested_models("ollama").0, Some("qwen3:8b"));
        assert_eq!(suggested_models("xai"), (None, None));
        assert_eq!(suggested_models("unknown"), (None, None));
    }

    #[test]
    fn every_offered_provider_is_a_builtin() {
        for (id, _, _) in PROVIDERS {
            assert!(builtin_provider(id).is_some(), "{id}");
        }
    }

    #[test]
    fn menu_answers() {
        let options = ["one", "two", "three"];
        assert_eq!(parse_selection("", &options, 1), Some(1));
        assert_eq!(parse_selection("3", &options, 0), Some(2));
        assert_eq!(parse_selection("0", &options, 0), None);
        assert_eq!(parse_selection("4", &options, 0), None);
        assert_eq!(parse_selection("TWO", &options, 0), Some(1));
        assert_eq!(parse_selection("nope", &options, 0), None);
    }

    #[test]
    fn language_answers() {
        assert_eq!(parse_languages("auto").expect("auto"), Vec::<String>::new());
        assert_eq!(parse_languages("").expect("empty"), Vec::<String>::new());
        assert_eq!(parse_languages("en").expect("en"), vec!["en"]);
        assert_eq!(
            parse_languages("EN, fr,en").expect("many"),
            vec!["en", "fr"]
        );
        assert!(parse_languages("english").is_err());
        assert!(parse_languages("e1").is_err());
    }
}
