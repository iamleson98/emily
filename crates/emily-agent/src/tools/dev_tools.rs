//! Tools of the `deep_work` sub-agent for working on code, all confined to the workspace:
//! `edit_file` (exact replacement), `search_files` (regex search and glob listing), `git_status`,
//! `git_diff`, `git_log` (read-only, with git's code-running features switched off) and
//! `check_log` (the full output of an earlier `run_check`).

use std::fmt::Write as _;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use emily_llm::ToolSpec;
use globset::{Glob, GlobMatcher};
use ignore::WalkBuilder;
use regex::RegexBuilder;
use serde_json::{Value, json};

use super::check_log::CheckLog;
use super::edit_text::{EditSpec, apply_edits};
use super::files::resolve_existing;
use super::platform_paths::{GIT_DATA_REFUSED, canonicalize, has_git_component};
use super::{Tool, ToolContext, opt_str_field, str_field};
use crate::error::AgentError;

/// Largest file `edit_file` and `search_files` read.
const MAX_FILE_BYTES: u64 = 1024 * 1024;
/// Rows `search_files` returns.
const MAX_MATCHES: usize = 100;
/// Files `search_files` lists for a glob alone.
const MAX_LISTED: usize = 200;
/// Characters of one matching line shown.
const MAX_LINE_CHARS: usize = 200;
/// Characters of a git result.
const MAX_GIT_CHARS: usize = 6000;
/// Characters of a check log window.
const LOG_WINDOW_CHARS: usize = 6000;
/// How long one git call may take.
const GIT_TIMEOUT: Duration = Duration::from_secs(30);

fn err(msg: impl Into<String>) -> AgentError {
    AgentError::tool(msg.into())
}

// ---------------------------------------------------------------------------------------------
// edit_file
// ---------------------------------------------------------------------------------------------

/// Replaces exact text in a file of the workspace.
pub struct EditFile;

#[async_trait]
impl Tool for EditFile {
    fn sensitive(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit_file".into(),
            description: "Replace exact text in an existing workspace file: `old` must appear \
                          once (add context to make it unique) unless replace_all is true. Use \
                          it for fixes instead of rewriting the file."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "old": {"type": "string", "description": "Exact text to replace."},
                    "new": {"type": "string", "description": "Replacement text."},
                    "replace_all": {"type": "boolean", "description": "Replace every match (default false)."}
                },
                "required": ["path", "old", "new"],
                "additionalProperties": false
            }),
        }
    }

    fn fixed_hint(&self) -> Option<String> {
        Some("Editing the file.".into())
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let path = str_field(&input, "path")?;
        let old = input
            .get("old")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| err("missing required string argument `old`"))?;
        let new = input
            .get("new")
            .and_then(Value::as_str)
            .ok_or_else(|| err("missing required string argument `new`"))?;
        if old == new {
            return Err(err("`old` and `new` are the same"));
        }
        let all = input
            .get("replace_all")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let full = resolve_existing(&ctx.workspace, path)?;
        let root = canonicalize(&ctx.workspace)?;
        if has_git_component(full.strip_prefix(&root).unwrap_or(&full)) {
            return Err(err(GIT_DATA_REFUSED));
        }
        let meta = std::fs::metadata(&full)?;
        if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
            return Err(err("that is not a text file of a size that can be edited"));
        }
        let text = std::fs::read_to_string(&full)
            .map_err(|_| err("that file is not UTF-8 text, so it cannot be edited"))?;
        let applied = apply_edits(
            &text,
            &[EditSpec {
                find: old.to_owned(),
                replace: new.to_owned(),
                all,
            }],
        )
        .map_err(err)?;
        std::fs::write(&full, applied.text.as_bytes())?;
        let lines: Vec<String> = applied
            .lines
            .iter()
            .map(|(a, b)| {
                if a == b {
                    a.to_string()
                } else {
                    format!("{a}-{b}")
                }
            })
            .collect();
        Ok(format!(
            "Edited {path}: {} replacement{} (lines {}).",
            applied.places,
            if applied.places == 1 { "" } else { "s" },
            lines.join(", ")
        ))
    }
}

// ---------------------------------------------------------------------------------------------
// search_files
// ---------------------------------------------------------------------------------------------

/// Searches the workspace's files with a regular expression, or lists files by glob.
pub struct SearchFiles;

fn glob_matcher(glob: &str) -> Result<GlobMatcher, AgentError> {
    // A bare name pattern ("*.rs") matches at any depth.
    let pattern = if glob.contains('/') {
        glob.to_owned()
    } else {
        format!("**/{glob}")
    };
    Glob::new(&pattern)
        .map(|g| g.compile_matcher())
        .map_err(|e| err(format!("bad glob: {e}")))
}

/// The rows of a search: files under `root` (names relative to `base`) matching `matcher`, and,
/// with a `regex`, their matching lines; and how many more there were.
fn walk_and_search(
    root: &Path,
    base: &Path,
    regex: Option<&regex::Regex>,
    matcher: Option<&GlobMatcher>,
) -> (Vec<String>, usize) {
    let mut rows: Vec<String> = Vec::new();
    let mut more = 0usize;
    let walker = WalkBuilder::new(root).follow_links(false).build();
    for entry in walker.flatten() {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let rel = entry.path().strip_prefix(base).unwrap_or(entry.path());
        if let Some(m) = matcher
            && !m.is_match(rel)
        {
            continue;
        }
        // Always `/`, as the globs are written, whatever the platform.
        let rel_text = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        let Some(re) = regex else {
            if rows.len() < MAX_LISTED {
                rows.push(rel_text);
            } else {
                more += 1;
            }
            continue;
        };
        if entry.metadata().is_ok_and(|m| m.len() > MAX_FILE_BYTES) {
            continue;
        }
        let Ok(bytes) = std::fs::read(entry.path()) else {
            continue;
        };
        if bytes.contains(&0) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        for (n, line) in text.lines().enumerate() {
            if re.is_match(line) {
                if rows.len() < MAX_MATCHES {
                    let shown: String = line.trim().chars().take(MAX_LINE_CHARS).collect();
                    rows.push(format!("{rel_text}:{}: {shown}", n + 1));
                } else {
                    more += 1;
                }
            }
        }
    }
    (rows, more)
}

#[async_trait]
impl Tool for SearchFiles {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "search_files".into(),
            description:
                "Search workspace files with a regex (rows `path:line: text`, up to 100), \
                          or, with only `glob`, list matching files. Skips .gitignore'd, hidden \
                          and binary files."
                    .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Regular expression. Omit to list files by glob."},
                    "glob": {"type": "string", "description": "Only files matching, e.g. \"*.py\" or \"src/**/*.rs\"."},
                    "path": {"type": "string", "description": "Folder to look in, relative to the workspace (default: all of it)."}
                },
                "additionalProperties": false
            }),
        }
    }

    fn fixed_hint(&self) -> Option<String> {
        Some("Searching the files.".into())
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let pattern = opt_str_field(&input, "pattern");
        let glob = opt_str_field(&input, "glob");
        if pattern.is_none() && glob.is_none() {
            return Err(err(
                "give a `pattern` to search for, or a `glob` to list files",
            ));
        }
        let root = match opt_str_field(&input, "path") {
            Some(p) if p != "." => resolve_existing(&ctx.workspace, p)?,
            _ => canonicalize(&ctx.workspace)?,
        };
        let regex = pattern
            .map(|p| {
                RegexBuilder::new(p)
                    .size_limit(1 << 20)
                    .build()
                    .map_err(|e| err(format!("bad regex: {e}")))
            })
            .transpose()?;
        let matcher = glob.map(glob_matcher).transpose()?;
        let base = canonicalize(&ctx.workspace)?;
        // Walking and reading files is blocking work.
        let (rows, more) = tokio::task::spawn_blocking(move || {
            walk_and_search(&root, &base, regex.as_ref(), matcher.as_ref())
        })
        .await
        .map_err(|e| err(format!("the search stopped: {e}")))?;
        if rows.is_empty() {
            return Ok("No matches.".into());
        }
        let mut out = rows.join("\n");
        if more > 0 {
            let _ = write!(out, "\n... and {more} more");
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------------------------
// git, read only
// ---------------------------------------------------------------------------------------------

/// Names of the filters the repository in `dir` configures, so they can be switched off.
fn configured_filters(config_text: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in config_text.lines() {
        // "filter.lfs.clean" from `git config --name-only --get-regexp`
        if let Some(rest) = line.trim().strip_prefix("filter.")
            && let Some((name, _)) = rest.rsplit_once('.')
            && !names.iter().any(|n| n == name)
        {
            names.push(name.to_owned());
        }
    }
    names
}

/// `git` in `dir` with everything switched off that could run code the repository (or the
/// user's own configuration) names: hooks, the file-system monitor, filters, external diff and
/// text conversion, attribute files, system and global config. `env` adds environment
/// variables (a private index, a private object folder).
pub(crate) async fn safe_git(
    dir: &Path,
    args: &[&str],
    env: &[(&str, String)],
) -> Result<String, String> {
    // Which filters does the repository configure? (reading config runs nothing)
    let filters = {
        let mut probe = tokio::process::Command::new("git");
        probe
            .args([
                "config",
                "--local",
                "--includes",
                "--name-only",
                "--get-regexp",
                r"^filter\.",
            ])
            .current_dir(dir);
        git_env(&mut probe);
        if let Some(parent) = dir.parent() {
            probe.env("GIT_CEILING_DIRECTORIES", parent);
        }
        probe
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        match tokio::time::timeout(GIT_TIMEOUT, probe.output()).await {
            Ok(Ok(out)) => configured_filters(&String::from_utf8_lossy(&out.stdout)),
            _ => Vec::new(),
        }
    };
    let mut cmd = tokio::process::Command::new("git");
    cmd.args([
        "--no-pager",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.quotepath=false",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.attributesFile=/dev/null",
        "-c",
        "core.untrackedCache=false",
        "-c",
        "gc.auto=0",
        "-c",
        "diff.external=",
    ]);
    for f in &filters {
        cmd.arg("-c").arg(format!("filter.{f}.clean=cat"));
        cmd.arg("-c").arg(format!("filter.{f}.smudge=cat"));
        cmd.arg("-c").arg(format!("filter.{f}.process="));
        cmd.arg("-c").arg(format!("filter.{f}.required=false"));
    }
    cmd.args(args).current_dir(dir);
    git_env(&mut cmd);
    // Never look for a repository above the workspace's parent: a folder of the user's that
    // happens to sit inside another repository is not that repository's business.
    if let Some(parent) = dir.parent() {
        cmd.env("GIT_CEILING_DIRECTORIES", parent);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let out = tokio::time::timeout(GIT_TIMEOUT, cmd.output())
        .await
        .map_err(|_| "git took too long".to_owned())?
        .map_err(|e| format!("git could not start: {e}"))?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr);
        let why = why.trim().lines().next().unwrap_or("git reported an error");
        return Err(why.to_owned());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// A clean environment for git: no user or system configuration, no prompts, no locks.
fn git_env(cmd: &mut tokio::process::Command) {
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin")
        .env("HOME", "/var/empty")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0");
}

fn clip(text: String) -> String {
    if text.chars().count() <= MAX_GIT_CHARS {
        return text;
    }
    let cut: String = text.chars().take(MAX_GIT_CHARS).collect();
    format!("{cut}\n[truncated]")
}

/// Which files changed: `git status`.
pub struct GitStatus;

#[async_trait]
impl Tool for GitStatus {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git_status".into(),
            description: "Which workspace files changed (git status, short form). Read only."
                .into(),
            input_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
        }
    }

    async fn call(&self, _input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let out = safe_git(
            &ctx.workspace,
            &["status", "--short", "--branch", "--ignore-submodules=all"],
            &[],
        )
        .await
        .map_err(|e| err(format!("git status failed: {e}")))?;
        Ok(clip(out))
    }
}

/// What changed: `git diff`, as a summary or a patch.
pub struct GitDiff;

#[async_trait]
impl Tool for GitDiff {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git_diff".into(),
            description: "Changes since the last commit: a per-file summary, or the patch with \
                          patch=true (capped). Read only."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Only this file or folder."},
                    "patch": {"type": "boolean", "description": "The full patch instead of the summary."}
                },
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let patch = input.get("patch").and_then(Value::as_bool).unwrap_or(false);
        let mut args = vec![
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--relative",
            "--ignore-submodules=all",
        ];
        args.push(if patch { "--patch" } else { "--stat" });
        args.push("HEAD");
        let rel;
        if let Some(p) = opt_str_field(&input, "path") {
            // Must exist inside the workspace.
            let full = resolve_existing(&ctx.workspace, p)?;
            let base = canonicalize(&ctx.workspace)?;
            rel = full
                .strip_prefix(&base)
                .unwrap_or(&full)
                .to_string_lossy()
                .into_owned();
            args.push("--");
            args.push(&rel);
        }
        let out = safe_git(&ctx.workspace, &args, &[])
            .await
            .map_err(|e| err(format!("git diff failed: {e}")))?;
        if out.trim().is_empty() {
            return Ok(
                "No changes since the last commit (new, untracked files are not shown).".into(),
            );
        }
        Ok(clip(out))
    }
}

/// The last commits: `git log`.
pub struct GitLog;

#[async_trait]
impl Tool for GitLog {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git_log".into(),
            description: "The last commits (hash, date, subject), at most 20. Read only.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {"n": {"type": "integer", "minimum": 1, "maximum": 20}},
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let n = input
            .get("n")
            .and_then(Value::as_u64)
            .unwrap_or(10)
            .clamp(1, 20);
        let count = format!("-{n}");
        let out = safe_git(
            &ctx.workspace,
            &["log", &count, "--date=short", "--format=%h %ad %s"],
            &[],
        )
        .await
        .map_err(|e| err(format!("git log failed: {e}")))?;
        Ok(clip(out))
    }
}

// ---------------------------------------------------------------------------------------------
// check_log
// ---------------------------------------------------------------------------------------------

/// Reads the full output of an earlier `run_check`.
pub struct CheckLogTool(pub CheckLog);

#[async_trait]
impl Tool for CheckLogTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "check_log".into(),
            description: "Read the full output of an earlier run_check (a window of 6000 \
                          characters from `offset`). Use it when the result says the output was \
                          cut."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "n": {"type": "integer", "description": "Check number from the result (default: the latest)."},
                    "offset": {"type": "integer", "minimum": 0, "description": "Character to start at (default 0)."}
                },
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        let n = input.get("n").and_then(Value::as_u64).map(|n| n as u32);
        let offset = input.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
        let Some((n, headline, text)) = self.0.log(n) else {
            return Err(err(
                "there is no such check output (run_check keeps the last few)",
            ));
        };
        let total = text.chars().count();
        let window: String = text.chars().skip(offset).take(LOG_WINDOW_CHARS).collect();
        let end = (offset + window.chars().count()).min(total);
        Ok(format!(
            "check {n}: {headline}\n[characters {offset}-{end} of {total}]\n{window}"
        ))
    }
}

#[cfg(test)]
#[path = "dev_tools_tests.rs"]
mod tests;
