//! `emily memory`: inspect and edit long-term memory from the terminal.

use std::process::Command;

use anyhow::{Context, Result, bail};
use emily_memory::tidy::{self, LlmStep, TidyOptions, TidyReport};
use emily_memory::{ConversationLog, Memory, MemoryStore};

use super::{Ctx, MemoryCmd, join_words};
use crate::runtime::{conversation_log_path, memory_dir};

/// Run a `memory` subcommand.
pub fn run(cmd: MemoryCmd, ctx: &Ctx) -> Result<()> {
    let dir = memory_dir()?;
    match cmd {
        MemoryCmd::Open => open_dir(&dir),
        MemoryCmd::List => {
            let store = open(&dir)?;
            list(&store.all_including_inactive());
            Ok(())
        }
        MemoryCmd::Show { id } => {
            let store = open(&dir)?;
            let memory = store
                .get(&id)
                .with_context(|| format!("no memory with id `{id}`"))?;
            print!("{}", render_full(&memory));
            Ok(())
        }
        MemoryCmd::Forget { id } => {
            let store = open(&dir)?;
            if store.delete(&id)? {
                println!("Forgot `{id}`.");
                Ok(())
            } else {
                bail!("no memory with id `{id}`")
            }
        }
        MemoryCmd::Tidy { dry_run, no_llm } => {
            let store = open(&dir)?;
            tidy_cmd(&store, ctx, dry_run, no_llm)
        }
        MemoryCmd::Search { query } => {
            let store = open(&dir)?;
            let query = join_words(&query);
            let hits = store.search(&query, 10);
            if hits.is_empty() {
                println!("No memories match \"{query}\".");
            }
            for (memory, score) in hits {
                println!("{:<32} {:>5.2}  {}", memory.id, score, one_line(&memory));
            }
            Ok(())
        }
    }
}

fn open(dir: &std::path::Path) -> Result<MemoryStore> {
    MemoryStore::open(dir)
        .with_context(|| format!("could not open the memory folder {}", dir.display()))
}

fn open_dir(dir: &std::path::Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
    let status = Command::new("open")
        .arg(dir)
        .status()
        .context("could not run `open`")?;
    if !status.success() {
        bail!("`open` exited with {status}");
    }
    Ok(())
}

fn list(memories: &[Memory]) {
    if memories.is_empty() {
        println!("No memories yet. Emily learns them from your conversations.");
        return;
    }
    let now = chrono::Utc::now();
    println!(
        "{:<32} {:<11} {:<3} {:<10} TITLE",
        "ID", "KIND", "PIN", "STATUS"
    );
    for m in memories {
        println!(
            "{:<32} {:<11} {:<3} {:<10} {}",
            m.id,
            m.kind.as_str(),
            if m.pinned { "yes" } else { "" },
            m.status(now),
            m.title
        );
    }
}

fn one_line(m: &Memory) -> String {
    let content = m.content.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut text = format!("{}: {content}", m.title);
    if text.chars().count() > 100 {
        text = text.chars().take(99).collect::<String>() + "…";
    }
    text
}

/// `emily memory tidy`: the weekly maintenance pass by hand. `--dry-run` only prints the plan.
/// The model (and so the Keychain) is touched only when there are duplicate clusters to merge
/// and neither `--dry-run` nor `--no-llm` was given.
fn tidy_cmd(store: &MemoryStore, ctx: &Ctx, dry_run: bool, no_llm: bool) -> Result<()> {
    let cfg = emily_core::Config::load_from(&ctx.config_path).unwrap_or_default();
    let log = if cfg.memory.conversation_log {
        Some(ConversationLog::open(&conversation_log_path()?)?)
    } else {
        None
    };
    let opts = TidyOptions {
        dry_run,
        merge_without_llm: no_llm,
        log_retention_days: cfg.memory.log_retention_days,
        now: chrono::Utc::now(),
    };
    let plan = tidy::plan(store, log.as_ref(), &opts);
    if dry_run {
        print!("{}", render_tidy(&plan, true));
        return Ok(());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("could not start the async runtime")?;
    let provider = if no_llm || plan.clusters.is_empty() {
        None
    } else {
        let profile = cfg.llm.profile(&cfg.memory.extract_profile)?;
        Some((
            build_provider(&cfg, &profile.provider)?,
            profile.model.clone(),
        ))
    };
    let step = provider.as_ref().map(|(p, model)| LlmStep {
        provider: &**p,
        model,
    });
    let report = runtime.block_on(tidy::run(store, log.as_ref(), step, &opts))?;
    store.claim_tidy(opts.now, 0); // record the run so the automatic weekly pass waits
    print!("{}", render_tidy(&report, false));
    Ok(())
}

/// Build the model provider for `provider_id` (this is where the Keychain is read).
fn build_provider(
    cfg: &emily_core::Config,
    provider_id: &str,
) -> Result<std::sync::Arc<dyn emily_llm::LlmProvider>> {
    use emily_core::config::ProviderKind;
    let p = cfg.llm.resolve_provider(provider_id)?;
    let key = match &p.key_id {
        Some(key_id) => Some(emily_core::secrets::resolve(key_id, p.key_env.as_deref())?),
        None => None,
    };
    let timeout = std::time::Duration::from_secs(cfg.llm.connect_timeout_secs.max(1));
    Ok(match p.kind {
        ProviderKind::Anthropic => {
            let key = key.context("this provider needs an API key (see `emily keys set`)")?;
            std::sync::Arc::new(emily_llm::anthropic::AnthropicProvider::new(
                provider_id,
                &p.base_url,
                key,
                p.headers.clone(),
                timeout,
            )?)
        }
        ProviderKind::OpenaiCompatible => {
            std::sync::Arc::new(emily_llm::openai::OpenAiCompatProvider::new(
                provider_id,
                &p.base_url,
                key,
                p.headers.clone(),
                timeout,
            )?)
        }
    })
}

/// Human-readable tidy report.
pub fn render_tidy(r: &TidyReport, dry_run: bool) -> String {
    let (retire, delete, trim) = if dry_run {
        ("Would retire", "Would delete", "Would trim")
    } else {
        ("Retired", "Deleted", "Trimmed")
    };
    let mut out = String::new();
    for c in &r.clusters {
        let verb = match c.status {
            "merged" => format!("merged into `{}`", c.kept.as_deref().unwrap_or("?")),
            "planned" => "would be merged (needs the model, or --no-llm)".to_string(),
            "distinct" => "left alone (the model says they differ)".to_string(),
            other => other.to_string(),
        };
        out.push_str(&format!("duplicates: {} {verb}\n", c.ids.join(", ")));
    }
    for id in &r.retired {
        out.push_str(&format!("{retire} `{id}` (unused for months)\n"));
    }
    for id in &r.pruned {
        out.push_str(&format!(
            "{delete} superseded `{id}` (older than 180 days)\n"
        ));
    }
    if r.log_removed > 0 {
        out.push_str(&format!(
            "{trim} {} conversation-log records (keeping {})\n",
            r.log_removed, r.log_kept
        ));
    }
    for w in &r.warnings {
        out.push_str(&format!("warning: {w}\n"));
    }
    if out.is_empty() {
        out.push_str("Nothing to tidy.\n");
    }
    out
}

/// The full text of one memory as `emily memory show` prints it.
pub fn render_full(m: &Memory) -> String {
    format!(
        "{title}\nid: {id}\nkind: {kind}{pinned}\nstatus: {status}\ncreated: {created}\nupdated: {updated}\n\n{content}\n",
        status = m.status(chrono::Utc::now()),
        title = m.title,
        id = m.id,
        kind = m.kind.as_str(),
        pinned = if m.pinned { " (pinned)" } else { "" },
        created = m.created.format("%Y-%m-%d %H:%M UTC"),
        updated = m.updated.format("%Y-%m-%d %H:%M UTC"),
        content = m.content,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use emily_memory::{MemoryDraft, MemoryKind};

    fn store() -> (tempfile::TempDir, MemoryStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = MemoryStore::open(dir.path()).expect("open");
        (dir, store)
    }

    #[test]
    fn rendering_includes_all_fields() {
        let (_dir, store) = store();
        let m = store
            .upsert(MemoryDraft {
                id: None,
                title: "Prefers metric units".into(),
                kind: MemoryKind::Preference,
                content: "Uses Celsius.".into(),
                pinned: true,
            })
            .expect("upsert");
        let text = render_full(&m);
        assert!(text.starts_with("Prefers metric units\n"));
        assert!(text.contains("kind: preference (pinned)"));
        assert!(text.ends_with("Uses Celsius.\n"));
        assert!(one_line(&m).starts_with("Prefers metric units: Uses Celsius."));
    }

    #[test]
    fn one_line_truncates_long_content() {
        let (_dir, store) = store();
        let m = store
            .upsert(MemoryDraft {
                id: None,
                title: "Long".into(),
                kind: MemoryKind::Fact,
                content: "word ".repeat(100),
                pinned: false,
            })
            .expect("upsert");
        assert!(one_line(&m).chars().count() <= 100);
    }

    #[test]
    fn tidy_report_renders_plan_and_result() {
        let report = TidyReport {
            clusters: vec![emily_memory::tidy::ClusterReport {
                ids: vec!["a".into(), "b".into()],
                kept: None,
                status: "planned",
            }],
            retired: vec!["old-project".into()],
            log_removed: 12,
            log_kept: 30,
            ..Default::default()
        };
        let dry = render_tidy(&report, true);
        assert!(dry.contains("a, b would be merged") && dry.contains("Would retire `old-project`"));
        assert!(dry.contains("Would trim 12"));
        assert_eq!(
            render_tidy(&TidyReport::default(), false),
            "Nothing to tidy.\n"
        );
    }
}
