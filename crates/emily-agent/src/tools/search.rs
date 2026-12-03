//! `search_files` and `find_files`: look for text inside files and for file names.
//!
//! Both read only, and only where `read_file` and `list_files` may read (the workspace, or a
//! folder under `~`), with the same off-limits places. On top of that they:
//! - respect `.gitignore` (also in folders that are not git repositories) and `.ignore`,
//! - skip hidden files and folders (so `.git`, `.ssh`, `.env`), `~/Library`, `~/Applications`
//!   and Emily's own data and log folders,
//! - never follow links (so a link cannot lead out of the folder searched),
//! - skip binary and very large files, and
//! - stop at a hard number of matches, characters, files and seconds, saying how much was left.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use emily_llm::ToolSpec;
use globset::{GlobBuilder, GlobMatcher};
use ignore::WalkBuilder;
use regex::RegexBuilder;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::file_ops::{FileEnv, FileOps, Mode};
use super::trust::Source;
use super::{Tool, ToolContext, opt_str_field, str_field};
use crate::error::AgentError;

/// Matches shown by `search_files`.
const MAX_MATCHES: usize = 100;
/// Characters of the `search_files` answer (below the tool-result cap).
const MAX_CHARS: usize = 6000;
/// Characters of one matching line shown.
const MAX_LINE_CHARS: usize = 200;
/// Matches counted before the search stops ("and at least N more").
const COUNT_LIMIT: usize = 2000;
/// Files a search opens.
const MAX_FILES_SCANNED: usize = 20_000;
/// Files a name search looks at.
const MAX_ENTRIES_SEEN: usize = 200_000;
/// Largest file that is searched.
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Lines longer than this are not searched (minified files).
const MAX_LINE_BYTES: usize = 20_000;
/// File names shown by `find_files`.
const MAX_FOUND: usize = 200;
/// Time a search may take.
const BUDGET: Duration = Duration::from_secs(12);
/// Folders that are never worth entering, with or without a `.gitignore`.
const NOISE_DIRS: &[&str] = &["node_modules", "__pycache__"];

fn err(msg: impl Into<String>) -> AgentError {
    AgentError::tool(msg.into())
}

/// A glob as people write it: `*.rs` means any `.rs` file at any depth; with a `/` it is matched
/// against the path inside the folder searched (`src/**/test_*.py`, `**/*.toml`).
pub(crate) fn glob_matcher(pattern: &str) -> Result<GlobMatcher, AgentError> {
    let p = pattern.trim().trim_start_matches("./");
    if p.is_empty() {
        return Err(err("the glob is empty"));
    }
    let full = if p.contains('/') {
        p.to_owned()
    } else {
        format!("**/{p}")
    };
    GlobBuilder::new(&full)
        .literal_separator(true)
        .case_insensitive(cfg!(windows))
        .build()
        .map(|g| g.compile_matcher())
        .map_err(|e| err(format!("bad glob `{pattern}`: {e}")))
}

/// A walker over `root` that follows the rules in the module docs.
fn walker(root: &Path, env: &Arc<FileEnv>) -> ignore::Walk {
    let env = Arc::clone(env);
    WalkBuilder::new(root)
        .hidden(true)
        .git_ignore(true)
        .git_exclude(true)
        // The user's global git config is theirs; results must not depend on it.
        .git_global(false)
        .ignore(true)
        // `.gitignore` counts in a plain folder too.
        .require_git(false)
        .parents(true)
        .follow_links(false)
        .sort_by_file_path(|a, b| a.cmp(b))
        .filter_entry(move |e| {
            if e.depth() == 0 || !e.file_type().is_some_and(|t| t.is_dir()) {
                return true;
            }
            let noisy = e
                .file_name()
                .to_str()
                .is_some_and(|n| NOISE_DIRS.contains(&n));
            !noisy && !env.skip_when_searching(e.path())
        })
        .build()
}

/// The path of `rel` below `base` as shown to the model and usable in the other file tools.
fn shown_path(base: &str, rel: &str) -> String {
    if rel.is_empty() {
        base.to_owned()
    } else if base.is_empty() {
        rel.to_owned()
    } else {
        format!("{}/{rel}", base.trim_end_matches('/'))
    }
}

/// `entry`'s path below `root`, with `/` separators.
fn relative(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Whether the result of a call that names a path outside the workspace is untrusted content.
fn outside_workspace(input: &Value) -> bool {
    input
        .get("path")
        .and_then(Value::as_str)
        .is_some_and(|p| !super::platform_paths::is_workspace_relative(p))
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn cut(s: &str, max: usize) -> String {
    let t = s.trim();
    if t.chars().count() > max {
        let head: String = t.chars().take(max).collect();
        format!("{head}…")
    } else {
        t.to_owned()
    }
}

/// What a text search found.
#[derive(Debug, Default)]
struct Found {
    lines: Vec<String>,
    total: usize,
    files_with_matches: usize,
    files_scanned: usize,
    /// The search stopped before it saw everything (too many matches, files or too slow).
    stopped_early: bool,
}

struct SearchParams<'a> {
    root: &'a Path,
    base: &'a str,
    re: &'a regex::Regex,
    glob: Option<&'a GlobMatcher>,
    env: &'a Arc<FileEnv>,
    cancel: &'a CancellationToken,
}

fn is_binary(head: &[u8]) -> bool {
    head.iter().take(8192).any(|b| *b == 0)
}

fn search(p: &SearchParams<'_>) -> Found {
    let started = Instant::now();
    let mut found = Found::default();
    let mut chars = 0;
    for entry in walker(p.root, p.env).flatten() {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        if p.cancel.is_cancelled() || started.elapsed() > BUDGET {
            found.stopped_early = true;
            break;
        }
        let rel = relative(p.root, entry.path());
        let name_rel = if rel.is_empty() {
            entry
                .path()
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            rel.clone()
        };
        if p.glob.is_some_and(|g| !g.is_match(&name_rel)) {
            continue;
        }
        if !entry.metadata().is_ok_and(|m| m.len() <= MAX_FILE_BYTES) {
            continue;
        }
        if found.files_scanned >= MAX_FILES_SCANNED {
            found.stopped_early = true;
            break;
        }
        let Ok(bytes) = std::fs::read(entry.path()) else {
            continue;
        };
        found.files_scanned += 1;
        if is_binary(&bytes) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        let shown = shown_path(p.base, &rel);
        let mut in_file = false;
        for (i, line) in text.lines().enumerate() {
            if line.len() > MAX_LINE_BYTES || !p.re.is_match(line) {
                continue;
            }
            in_file = true;
            found.total += 1;
            if found.lines.len() < MAX_MATCHES {
                let row = format!("{shown}:{}: {}", i + 1, cut(line, MAX_LINE_CHARS));
                if chars + row.len() < MAX_CHARS {
                    chars += row.len() + 1;
                    found.lines.push(row);
                }
            }
            if found.total >= COUNT_LIMIT {
                found.stopped_early = true;
                break;
            }
        }
        if in_file {
            found.files_with_matches += 1;
        }
        if found.stopped_early {
            break;
        }
    }
    found
}

/// Looks for text inside files.
pub struct SearchFiles(pub(crate) FileOps);

#[async_trait]
impl Tool for SearchFiles {
    /// Text from files outside the workspace counts as untrusted, as with `read_file`.
    fn untrusted_for(&self, input: &Value) -> bool {
        outside_workspace(input)
    }

    /// The user's own files (read from outside the workspace).
    fn source(&self) -> Source {
        Source::UserFiles
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "search_files".into(),
            description: "Search text inside the files of a folder (the workspace by default, or \
                          a ~/ folder); plain text unless regex=true. Returns up to 100 \
                          `path:line: text` rows plus a count of the rest. Skips .gitignore'd, \
                          hidden and binary files. Use it instead of guessing where something \
                          is."
            .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Text to look for (a regular expression when regex=true)."},
                    "path": {"type": "string", "description": "Folder or file to search: workspace-relative or ~/ (default: the workspace)."},
                    "glob": {"type": "string", "description": "Only files whose name or path matches, e.g. \"*.rs\" or \"src/**/*.py\"."},
                    "regex": {"type": "boolean", "description": "Treat pattern as a regular expression (default false)."},
                    "case_insensitive": {"type": "boolean", "description": "Ignore upper and lower case (default false)."}
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
        }
    }

    fn fixed_hint(&self) -> Option<String> {
        Some("Searching the files.".into())
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let ops = &self.0;
        let pattern = input
            .get("pattern")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
            .ok_or_else(|| err("missing required string argument `pattern`"))?
            .to_owned();
        let as_regex = input.get("regex").and_then(Value::as_bool).unwrap_or(false);
        let ci = input
            .get("case_insensitive")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let source = if as_regex {
            pattern.clone()
        } else {
            regex::escape(&pattern)
        };
        let re = RegexBuilder::new(&source)
            .case_insensitive(ci)
            .size_limit(1 << 20)
            .build()
            .map_err(|e| {
                err(format!(
                    "not a valid regular expression ({e}); for plain text leave regex off"
                ))
            })?;
        let glob = opt_str_field(&input, "glob")
            .map(glob_matcher)
            .transpose()?;
        let r = ops.resolve(
            ctx,
            opt_str_field(&input, "path").unwrap_or("."),
            Mode::Existing,
        )?;
        let base = ops.show(ctx, &r.full);
        let env = Arc::clone(ops.env());
        let cancel = ctx.cancel.clone();
        let root = r.full;
        let found = tokio::task::spawn_blocking(move || {
            search(&SearchParams {
                root: &root,
                base: &base,
                re: &re,
                glob: glob.as_ref(),
                env: &env,
                cancel: &cancel,
            })
        })
        .await
        .map_err(|e| err(format!("search failed: {e}")))?;
        Ok(report(&pattern, &found))
    }
}

fn report(pattern: &str, f: &Found) -> String {
    let what = cut(pattern, 40);
    if f.total == 0 {
        let more = if f.stopped_early {
            " (I stopped early; narrow the folder or glob)"
        } else {
            ""
        };
        return format!(
            "No matches for “{what}” in {}{more}.",
            plural(f.files_scanned, "file", "files")
        );
    }
    let plus = if f.stopped_early { "+" } else { "" };
    let mut out = format!(
        "{}{plus} for “{what}” in {}{plus}:\n{}",
        plural(f.total, "match", "matches"),
        plural(f.files_with_matches, "file", "files"),
        f.lines.join("\n")
    );
    let left = f.total - f.lines.len();
    if left > 0 {
        let at_least = if f.stopped_early { "at least " } else { "" };
        out.push_str(&format!(
            "\n… and {at_least}{left} more not shown (narrow it with `path` or `glob`)"
        ));
    }
    out
}

/// Looks for file names.
pub struct FindFiles(pub(crate) FileOps);

#[async_trait]
impl Tool for FindFiles {
    /// File names from outside the workspace are data too (see `list_files`).
    fn untrusted_for(&self, input: &Value) -> bool {
        outside_workspace(input)
    }

    /// The user's own files (read from outside the workspace).
    fn source(&self) -> Source {
        Source::UserFiles
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "find_files".into(),
            description: "Find files by name with a glob, in the workspace or a ~/ folder: \
                          `*.toml` (any depth), `**/*.toml`, `src/**/test_*.py`. Returns paths, \
                          at most 200. Skips .gitignore'd and hidden files."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Glob for the file name or path."},
                    "path": {"type": "string", "description": "Folder to search: workspace-relative or ~/ (default: the workspace)."}
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
        }
    }

    fn fixed_hint(&self) -> Option<String> {
        Some("Looking for the files.".into())
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let ops = &self.0;
        let pattern = str_field(&input, "pattern")?.to_owned();
        let glob = glob_matcher(&pattern)?;
        let r = ops.resolve(
            ctx,
            opt_str_field(&input, "path").unwrap_or("."),
            Mode::Existing,
        )?;
        if !r.full.is_dir() {
            return Err(err("that is a file, not a folder; use read_file"));
        }
        let base = ops.show(ctx, &r.full);
        let env = Arc::clone(ops.env());
        let cancel = ctx.cancel.clone();
        let root = r.full;
        let (names, stopped) = tokio::task::spawn_blocking(move || {
            let started = Instant::now();
            let mut names = Vec::new();
            let mut seen = 0;
            let mut stopped = false;
            for entry in walker(&root, &env).flatten() {
                if !entry.file_type().is_some_and(|t| t.is_file()) {
                    continue;
                }
                seen += 1;
                if seen > MAX_ENTRIES_SEEN || cancel.is_cancelled() || started.elapsed() > BUDGET {
                    stopped = true;
                    break;
                }
                let rel = relative(&root, entry.path());
                if glob.is_match(&rel) {
                    names.push(shown_path(&base, &rel));
                }
            }
            names.sort();
            (names, stopped)
        })
        .await
        .map_err(|e| err(format!("search failed: {e}")))?;
        if names.is_empty() {
            return Ok(format!(
                "No files match “{}”{}.",
                cut(&pattern, 40),
                if stopped {
                    " (I stopped early; narrow the folder)"
                } else {
                    ""
                }
            ));
        }
        let total = names.len();
        let plus = if stopped { "+" } else { "" };
        let mut out = format!(
            "{}{plus} for “{}”:\n{}",
            plural(total, "file", "files"),
            cut(&pattern, 40),
            names
                .iter()
                .take(MAX_FOUND)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
        if total > MAX_FOUND {
            out.push_str(&format!("\n… and {} more not shown", total - MAX_FOUND));
        }
        Ok(out)
    }
}

// Every system: the protected folder is `~/Library` on macOS and `~\AppData` on Windows.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{TempDir, make_link, skipped, test_ctx};
    use crate::tools::platform_paths::{WINDOWS, canonicalize};

    /// The protected folder in the home folder.
    const LIB: &str = if WINDOWS { "AppData" } else { "Library" };
    /// Emily's data folder, relative to the home folder.
    const DATA_REL: &str = if WINDOWS {
        "AppData/Roaming/emily"
    } else {
        "Library/Application Support/emily"
    };

    struct Fx {
        _tmp: TempDir,
        home: std::path::PathBuf,
        ws: std::path::PathBuf,
        ops: FileOps,
    }

    fn fx() -> Fx {
        let tmp = TempDir::new("search");
        let root = canonicalize(tmp.path()).unwrap();
        let home = root.join("home");
        let ws = home.join("Documents").join("proj");
        let data = DATA_REL.split('/').fold(home.clone(), |p, c| p.join(c));
        for d in [&ws, &data, &home.join("Desktop"), &home.join(".ssh")] {
            std::fs::create_dir_all(d).unwrap();
        }
        let env = Arc::new(FileEnv::new(
            &home,
            std::slice::from_ref(&data),
            root.join("backups"),
        ));
        Fx {
            _tmp: tmp,
            home,
            ws,
            ops: FileOps::new(env),
        }
    }

    fn put(base: &Path, rel: &str, text: &str) {
        let p = base.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    async fn search_with(f: &Fx, args: Value) -> Result<String, AgentError> {
        SearchFiles(f.ops.clone())
            .call(args, &test_ctx(&f.ws))
            .await
    }

    async fn find_with(f: &Fx, args: Value) -> Result<String, AgentError> {
        FindFiles(f.ops.clone()).call(args, &test_ctx(&f.ws)).await
    }

    #[tokio::test]
    async fn finds_text_with_line_numbers_and_paths_for_the_other_tools() {
        let f = fx();
        put(&f.ws, "src/main.rs", "fn main() {\n    run(1);\n}\n");
        put(&f.ws, "src/lib.rs", "pub fn run(x: u8) {}\n// run again\n");
        put(&f.ws, "README.md", "How to run it\n");
        let out = search_with(&f, json!({"pattern": "run"})).await.unwrap();
        assert!(out.starts_with("4 matches for “run” in 3 files:"), "{out}");
        assert!(
            out.contains("src/main.rs:2:     run(1);") || out.contains("src/main.rs:2: run(1);"),
            "{out}"
        );
        assert!(out.contains("src/lib.rs:1: pub fn run(x: u8) {}"), "{out}");
        assert!(out.contains("README.md:1: How to run it"), "{out}");
        // Glob filter by name at any depth, and with a path.
        let out = search_with(&f, json!({"pattern": "run", "glob": "*.rs"}))
            .await
            .unwrap();
        assert!(
            out.starts_with("3 matches") && !out.contains("README"),
            "{out}"
        );
        let out = search_with(&f, json!({"pattern": "run", "glob": "src/lib.rs"}))
            .await
            .unwrap();
        assert!(out.starts_with("2 matches"), "{out}");
        let out = search_with(&f, json!({"pattern": "run", "path": "src"}))
            .await
            .unwrap();
        assert!(out.contains("src/main.rs:2"), "{out}");
        assert!(!out.contains("README"));
    }

    #[tokio::test]
    async fn plain_text_regex_and_case() {
        let f = fx();
        put(&f.ws, "a.txt", "foo(bar)\nFOO baz\nfoo.*\n");
        // Plain text: special characters are literal.
        let out = search_with(&f, json!({"pattern": "foo(bar)"}))
            .await
            .unwrap();
        assert!(out.starts_with("1 match "), "{out}");
        let out = search_with(&f, json!({"pattern": "foo.*"})).await.unwrap();
        assert!(out.starts_with("1 match "), "{out}");
        // Regex.
        let out = search_with(&f, json!({"pattern": "^foo\\(\\w+\\)$", "regex": true}))
            .await
            .unwrap();
        assert!(out.starts_with("1 match "), "{out}");
        // Case.
        let out = search_with(&f, json!({"pattern": "foo", "case_insensitive": true}))
            .await
            .unwrap();
        assert!(out.starts_with("3 matches"), "{out}");
        let out = search_with(&f, json!({"pattern": "foo"})).await.unwrap();
        assert!(out.starts_with("2 matches"), "{out}");
        // A bad regular expression says what to do.
        let e = search_with(&f, json!({"pattern": "(", "regex": true}))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("plain text"), "{e}");
        assert!(search_with(&f, json!({"pattern": ""})).await.is_err());
        let out = search_with(&f, json!({"pattern": "nothing like it"}))
            .await
            .unwrap();
        assert!(out.starts_with("No matches"), "{out}");
    }

    #[tokio::test]
    async fn gitignore_hidden_binary_and_noise_are_skipped() {
        let f = fx();
        put(&f.ws, ".gitignore", "target/\n*.log\n");
        put(&f.ws, "target/debug/x.rs", "needle\n");
        put(&f.ws, "build.log", "needle\n");
        put(&f.ws, ".hidden/secret.txt", "needle\n");
        put(&f.ws, ".env", "needle\n");
        put(&f.ws, "node_modules/pkg/index.js", "needle\n");
        put(&f.ws, "src/ok.rs", "needle\n");
        std::fs::write(f.ws.join("bin.dat"), b"needle\0\0binary").unwrap();
        // No .git folder here: .gitignore still counts.
        let out = search_with(&f, json!({"pattern": "needle"})).await.unwrap();
        assert!(out.starts_with("1 match "), "{out}");
        assert!(out.contains("src/ok.rs:1"), "{out}");
        // find_files follows the same rules.
        let out = find_with(&f, json!({"pattern": "*"})).await.unwrap();
        assert!(
            out.contains("src/ok.rs") && !out.contains(".gitignore"),
            "{out}"
        );
        assert!(
            !out.contains("target") && !out.contains("build.log") && !out.contains(".env"),
            "{out}"
        );
        assert!(!out.contains("node_modules"), "{out}");
    }

    #[tokio::test]
    async fn links_do_not_lead_out_and_protected_places_are_refused() {
        const T: &str = "links_do_not_lead_out_and_protected_places_are_refused";
        let f = fx();
        put(&f.home, ".ssh/id_rsa", "needle\n");
        put(&f.home, &format!("{DATA_REL}/config.toml"), "needle\n");
        put(&f.home, "Desktop/note.txt", "needle\n");
        let mut bad = vec![
            "~/.ssh".to_owned(),
            format!("~/{LIB}"),
            format!("~/{DATA_REL}"),
            "/etc".into(),
            "../x".into(),
        ];
        if WINDOWS {
            // A folder that exists, outside the home folder.
            bad.push("C:\\Windows".into());
        }
        match make_link(&f.home.join(".ssh"), &f.ws.join("sneaky")) {
            Ok(_) => bad.push("sneaky".into()),
            Err(why) => skipped(T, &why),
        }
        // A link to a file needs a symlink (Windows has no junction for a file).
        if let Err(why) = make_link(
            &f.home.join("Desktop/note.txt"),
            &f.ws.join("note-link.txt"),
        ) {
            skipped(T, &why);
        }
        put(&f.ws, "own.txt", "needle\n");
        let out = search_with(&f, json!({"pattern": "needle"})).await.unwrap();
        assert!(out.starts_with("1 match "), "{out}");
        for bad in &bad {
            assert!(
                search_with(&f, json!({"pattern": "needle", "path": bad}))
                    .await
                    .is_err(),
                "{bad}"
            );
            assert!(
                find_with(&f, json!({"pattern": "*", "path": bad}))
                    .await
                    .is_err(),
                "{bad}"
            );
        }
        // Searching all of home never enters the protected places.
        let out = search_with(&f, json!({"pattern": "needle", "path": "~"}))
            .await
            .unwrap();
        assert!(
            out.contains("~/Desktop/note.txt:1") && out.contains("~/Documents/proj/own.txt:1"),
            "{out}"
        );
        assert!(
            !out.contains(".ssh") && !out.contains(LIB) && !out.contains("emily"),
            "{out}"
        );
        // A forbidden folder below an allowed one is skipped, not entered.
        let out = find_with(&f, json!({"pattern": "**/*.toml", "path": "~"}))
            .await
            .unwrap();
        assert!(out.starts_with("No files match"), "{out}");
    }

    #[tokio::test]
    async fn results_are_capped_and_say_how_many_are_left() {
        let f = fx();
        let many: String = (0..250).map(|i| format!("hit {i}\n")).collect();
        put(&f.ws, "big.txt", &many);
        let out = search_with(&f, json!({"pattern": "hit"})).await.unwrap();
        assert!(out.starts_with("250 matches"), "{out}");
        assert_eq!(
            out.lines().filter(|l| l.starts_with("big.txt:")).count(),
            MAX_MATCHES
        );
        assert!(out.contains("… and 150 more not shown"), "{out}");
        // Long lines are cut; the character cap holds.
        let long = format!("hit {}\n", "x".repeat(5000));
        put(&f.ws, "long.txt", &long.repeat(100));
        let out = search_with(&f, json!({"pattern": "hit", "path": "long.txt"}))
            .await
            .unwrap();
        assert!(out.len() < MAX_CHARS + 500, "{}", out.len());
        assert!(out.contains("…"), "lines are cut");
        assert!(out.contains("more not shown"), "{out}");
        // Names.
        for i in 0..230 {
            put(&f.ws, &format!("many/f{i:03}.cfg"), "");
        }
        let out = find_with(&f, json!({"pattern": "*.cfg"})).await.unwrap();
        assert!(out.starts_with("230 files"), "{out}");
        assert_eq!(
            out.lines().filter(|l| l.starts_with("many/")).count(),
            MAX_FOUND
        );
        assert!(out.contains("… and 30 more not shown"), "{out}");
    }

    #[tokio::test]
    async fn find_files_globs() {
        let f = fx();
        for p in [
            "Cargo.toml",
            "crates/a/Cargo.toml",
            "src/test_a.py",
            "src/x/test_b.py",
            "src/c.py",
            "docs/test_c.py",
        ] {
            put(&f.ws, p, "x");
        }
        let out = find_with(&f, json!({"pattern": "**/*.toml"}))
            .await
            .unwrap();
        assert!(
            out.contains("Cargo.toml\n") && out.contains("crates/a/Cargo.toml"),
            "{out}"
        );
        let out = find_with(&f, json!({"pattern": "src/**/test_*.py"}))
            .await
            .unwrap();
        assert!(out.starts_with("2 files"), "{out}");
        assert!(
            out.contains("src/test_a.py") && out.contains("src/x/test_b.py"),
            "{out}"
        );
        let out = find_with(&f, json!({"pattern": "test_*.py", "path": "src"}))
            .await
            .unwrap();
        assert!(out.starts_with("2 files") && !out.contains("docs"), "{out}");
        let out = find_with(&f, json!({"pattern": "*.{toml,py}"}))
            .await
            .unwrap();
        assert!(out.starts_with("6 files"), "{out}");
        assert!(find_with(&f, json!({"pattern": "[a"})).await.is_err());
        assert!(
            find_with(&f, json!({"pattern": "*", "path": "src/c.py"}))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn outside_results_are_untrusted_like_reads() {
        let f = fx();
        let s = SearchFiles(f.ops.clone());
        let t = FindFiles(f.ops.clone());
        for tool in [&s as &dyn Tool, &t as &dyn Tool] {
            assert!(tool.untrusted_for(&json!({"path": "~/Desktop"})));
            assert!(!tool.untrusted_for(&json!({"path": "src"})));
            assert!(!tool.untrusted_for(&json!({})));
            assert!(!tool.sensitive());
        }
    }
}
