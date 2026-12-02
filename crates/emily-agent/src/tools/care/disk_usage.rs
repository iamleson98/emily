//! `disk_usage`: free space, the largest folders under home, and what `cleanup` could free.
//! Read-only. The slow part runs on a blocking thread with a 20 second limit that the user's
//! cancel also stops; the answer is reused for ten minutes.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::cleanup::scan_all;
use super::walk::{Limit, Measured, measure_many, volume_of};
use super::{Care, count_of, fit_lines};
use crate::error::AgentError;
use crate::tools::size::human_size;
use crate::tools::trust::Source;
use crate::tools::{Tool, ToolContext, opt_str_field, or_cancelled, summary_excerpt};

/// Time the measuring may take.
const LIMIT: Duration = Duration::from_secs(20);
/// Folders listed.
const TOP: usize = 12;
/// Longest answer.
const MAX_CHARS: usize = 1500;
/// Folders named in the speakable first line.
const SPOKEN: usize = 3;
/// Unreadable folders named.
const NAMED_UNREADABLE: usize = 3;

/// `disk_usage`.
pub struct DiskUsage {
    care: Arc<Care>,
}

impl DiskUsage {
    /// The tool, over the shared environment.
    pub fn new(care: Arc<Care>) -> Self {
        Self { care }
    }

    /// The folder to look at: `~` (default), `~/x`, an absolute path or a path relative to home,
    /// below the home folder.
    fn resolve(&self, input: Option<&str>) -> Result<PathBuf, AgentError> {
        let home = &self.care.home;
        let Some(text) = input else {
            return Ok(home.clone());
        };
        let rest = text.strip_prefix('~').unwrap_or(text);
        let wanted = if text.starts_with('/') {
            PathBuf::from(text)
        } else {
            home.join(rest.trim_start_matches('/'))
        };
        if wanted.components().any(|c| c == Component::ParentDir) {
            return Err(AgentError::tool("that folder is outside your home folder"));
        }
        let full = wanted
            .canonicalize()
            .map_err(|_| AgentError::tool("no such folder"))?;
        if !full.starts_with(home) {
            return Err(AgentError::tool("that folder is outside your home folder"));
        }
        if !full.is_dir() {
            return Err(AgentError::tool("that is a file, not a folder"));
        }
        Ok(full)
    }
}

/// "22 gigabytes free of 460": the unit of the total is dropped when it is the same.
fn free_of_total(free: u64, total: u64) -> String {
    let (f, t) = (human_size(free), human_size(total));
    match (f.split_once(' '), t.split_once(' ')) {
        (Some((_, fu)), Some((tn, tu))) if fu == tu => format!("{f} free of {tn}"),
        _ => format!("{f} free of {t}"),
    }
}

/// The folders directly below `dir`, measured, largest first.
fn largest_folders(dir: &Path, limit: &Limit) -> (Vec<(String, Measured)>, Measured) {
    let volume = volume_of(dir);
    let mut paths = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if entry
                .path()
                .symlink_metadata()
                .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
            {
                paths.push(entry.path());
            }
        }
    }
    let measured = measure_many(&paths, volume, limit);
    let mut all = Measured::default();
    let mut rows = Vec::new();
    for (path, m) in paths.iter().zip(measured) {
        all.unreadable.extend(m.unreadable.iter().cloned());
        all.partial |= m.partial;
        let name = path
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        rows.push((name, m));
    }
    rows.sort_by_key(|(_, m)| std::cmp::Reverse(m.bytes));
    (rows, all)
}

#[async_trait]
impl Tool for DiskUsage {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "disk_usage".into(),
            description: "Free disk space, the 12 largest folders under home (or under path, a \
                          folder in ~) and what cleanup could free. Read-only. Slow the first \
                          time, cached 10 minutes. Say the first sentence."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "additionalProperties": false
            }),
        }
    }

    fn fixed_hint(&self) -> Option<String> {
        Some("Checking your disk space.".into())
    }

    /// Folder names from the user's disk.
    fn source(&self) -> Source {
        Source::UserFiles
    }

    fn untrusted(&self) -> bool {
        true
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(40)
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let dir = self.resolve(opt_str_field(&input, "path"))?;
        if let Some(text) = self.care.cached_usage(&dir) {
            return Ok(text);
        }
        let limit = Limit {
            deadline: Instant::now() + LIMIT,
            cancel: ctx.cancel.clone(),
        };
        let scan_dir = dir.clone();
        let scan_limit = limit.clone();
        let folders = tokio::task::spawn_blocking(move || largest_folders(&scan_dir, &scan_limit));
        let care = Arc::clone(&self.care);
        let catalogue_limit = limit.clone();
        let both = async move {
            let catalogue = scan_all(&care, &catalogue_limit).await;
            let folders = folders
                .await
                .map_err(|e| AgentError::tool(format!("the measuring failed: {e}")))?;
            Ok::<_, AgentError>((folders, catalogue))
        };
        let ((rows, walked), catalogue) = tokio::time::timeout(
            LIMIT + Duration::from_secs(5),
            or_cancelled(&ctx.cancel, both),
        )
        .await
        .map_err(|_| AgentError::tool("measuring took too long"))???;
        if ctx.cancel.is_cancelled() {
            return Err(AgentError::Cancelled);
        }

        // The speakable first line.
        let mut first = match self.care.space(&dir) {
            Some((free, total)) => format!("You have {}.", free_of_total(free, total)),
            None => "I could not read how much space is free.".to_owned(),
        };
        let biggest: Vec<String> = rows
            .iter()
            .take(SPOKEN)
            .map(|(name, m)| format!("{} {}", summary_excerpt(name, 30), human_size(m.bytes)))
            .collect();
        if !biggest.is_empty() {
            first.push_str(&format!(" Biggest: {}.", biggest.join(", ")));
        }
        let mut out = first;
        if !rows.is_empty() {
            out.push_str(&format!(
                "\nLargest folders in {} (space on the disk):",
                self.care.show(&dir)
            ));
            for (i, (name, m)) in rows.iter().take(TOP).enumerate() {
                out.push_str(&format!(
                    "\n{}. {}: {}",
                    i + 1,
                    summary_excerpt(name, 40),
                    human_size(m.bytes)
                ));
            }
        }
        if !catalogue.items.is_empty() {
            let list: Vec<String> = catalogue
                .items
                .iter()
                .map(|i| {
                    let size = i.bytes.map_or_else(|| "size not known".into(), human_size);
                    format!("{} {size}", i.id())
                })
                .collect();
            out.push_str(&format!(
                "\ncleanup could free about {}: {}",
                human_size(catalogue.total()),
                list.join(", ")
            ));
        }
        let mut unreadable = walked.unreadable;
        unreadable.extend(catalogue.unreadable.iter().cloned());
        unreadable.sort();
        unreadable.dedup();
        if !unreadable.is_empty() {
            let mut names: Vec<String> = unreadable
                .iter()
                .take(NAMED_UNREADABLE)
                .map(|p| self.care.show(p))
                .collect();
            if unreadable.len() > NAMED_UNREADABLE {
                names.push(format!("and {} more", unreadable.len() - NAMED_UNREADABLE));
            }
            out.push_str(&format!(
                "\n{} macOS would not let me read, not counted: {}",
                count_of(unreadable.len(), "folder", "folders"),
                names.join(", ")
            ));
        }
        if walked.partial || limit.hit() {
            out.push_str(
                "\nI stopped measuring after 20 seconds, so the sizes are at least these.",
            );
        }
        let out = fit_lines(&out, MAX_CHARS);
        self.care.cache_usage(dir, out.clone());
        Ok(out)
    }
}

#[cfg(test)]
#[path = "disk_usage_tests.rs"]
mod tests;
