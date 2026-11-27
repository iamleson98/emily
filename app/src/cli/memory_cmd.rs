//! `javis memory`: inspect and edit long-term memory from the terminal.

use std::process::Command;

use anyhow::{Context, Result, bail};
use javis_memory::{Memory, MemoryStore};

use super::{Ctx, MemoryCmd, join_words};
use crate::runtime::memory_dir;

/// Run a `memory` subcommand.
pub fn run(cmd: MemoryCmd, _ctx: &Ctx) -> Result<()> {
    let dir = memory_dir()?;
    match cmd {
        MemoryCmd::Open => open_dir(&dir),
        MemoryCmd::List => {
            let store = open(&dir)?;
            list(&store.all());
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
        println!("No memories yet. Javis learns them from your conversations.");
        return;
    }
    println!("{:<32} {:<11} {:<3} TITLE", "ID", "KIND", "PIN");
    for m in memories {
        println!(
            "{:<32} {:<11} {:<3} {}",
            m.id,
            m.kind.as_str(),
            if m.pinned { "yes" } else { "" },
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

/// The full text of one memory as `javis memory show` prints it.
pub fn render_full(m: &Memory) -> String {
    format!(
        "{title}\nid: {id}\nkind: {kind}{pinned}\ncreated: {created}\nupdated: {updated}\n\n{content}\n",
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
    use javis_memory::{MemoryDraft, MemoryKind};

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
}
