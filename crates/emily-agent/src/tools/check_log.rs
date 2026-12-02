//! What a job did about its code, as code saw it, and the last line of its summary.
//!
//! [`CheckLog`] counts every successful write (any file) and keeps the latest result of each
//! check (by command and folder). From that, [`CheckLog::state`] says whether the code was
//! checked after its last change, and [`seal_summary`] builds the job summary: the model's words
//! are only kept next to a real, passing check, and the last line is made here, never by the
//! model.

use std::collections::BTreeMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use regex::Regex;

use super::check_plan::CheckKind;
use super::check_result::{CheckOutcome, CheckReport};

/// The label of the last line of a job summary.
pub const CHECKS_PREFIX: &str = "Checks:";
/// Full outputs kept for `check_log`.
const MAX_KEPT_LOGS: usize = 6;

/// Extensions (and names) of files that count as code.
const CODE_EXTENSIONS: &[&str] = &[
    "rs", "py", "js", "mjs", "cjs", "ts", "tsx", "jsx", "go", "swift", "java", "kt", "kts", "c",
    "cc", "cpp", "cxx", "h", "hpp", "cs", "rb", "php", "sh", "lua", "scala", "dart", "zig", "m",
    "mm", "vue", "svelte", "html", "htm", "css", "scss", "sass", "less", "sql", "ipynb", "yml",
    "yaml",
];
const CODE_FILE_NAMES: &[&str] = &[
    "Cargo.toml",
    "package.json",
    "go.mod",
    "Makefile",
    "pyproject.toml",
    "build.gradle",
    "pom.xml",
    "Package.swift",
    "Dockerfile",
    "CMakeLists.txt",
    "requirements.txt",
];

/// Whether writing `path` changes code (a source file or a build file).
pub(crate) fn is_code_path(path: &str) -> bool {
    let p = Path::new(path.trim());
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    CODE_FILE_NAMES.contains(&name)
        || p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| CODE_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

struct Entry {
    seq: u64,
    outcome: CheckOutcome,
    kind: CheckKind,
    headline: String,
    /// Tests that passed, when a summary said so.
    tests: u64,
    /// It ran only a part of the work.
    scoped: bool,
    /// How the workspace's code looked when it finished.
    fingerprint: u64,
}

#[derive(Default)]
struct LogState {
    seq: u64,
    /// The last successful write of any file.
    last_write: Option<u64>,
    /// Whether any code was written.
    code_written: bool,
    /// The latest result of each check, by command and folder.
    entries: BTreeMap<String, Entry>,
    logs: Vec<(u32, String, String)>,
    next_log: u32,
    /// The folder whose code is fingerprinted (when known).
    workspace: Option<PathBuf>,
}

/// What a job did about code and checks, kept by code. The model cannot change it.
#[derive(Clone, Default)]
pub struct CheckLog(Arc<Mutex<LogState>>);

/// Where a job stands about its code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckState {
    /// No code file was written.
    NoCode,
    /// Code was written and no check ran.
    NotRun,
    /// Checks ran, but something was written after them. Holds what they said.
    Stale(Vec<String>),
    /// The checks that ran after the last write.
    Checked {
        /// What each said (first lines).
        lines: Vec<String>,
        /// At least one passed, and none had a problem.
        verified: bool,
        /// At least one failed, timed out or was blocked.
        problem: bool,
    },
}

/// A fingerprint of the code files under `ws` (name, size, modification time): it changes when
/// code is rewritten by anything, not only by a tool the log heard about. Build output,
/// dependency folders and hidden folders are left out.
fn fingerprint(ws: &Path) -> u64 {
    const SKIPPED: &[&str] = &[
        "target",
        "node_modules",
        "__pycache__",
        "venv",
        "dist",
        "build",
    ];
    const MAX_FILES: usize = 50_000;
    let mut files: Vec<(String, u64, u128)> = Vec::new();
    let walker = ignore::WalkBuilder::new(ws)
        .follow_links(false)
        .filter_entry(|e| !e.file_name().to_str().is_some_and(|n| SKIPPED.contains(&n)))
        .build();
    for entry in walker.flatten() {
        if files.len() >= MAX_FILES {
            break;
        }
        let path = entry.path();
        if !path.to_str().is_some_and(is_code_path) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let nanos = meta
            .modified()
            .ok()
            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        let rel = path.strip_prefix(ws).unwrap_or(path);
        files.push((rel.to_string_lossy().into_owned(), meta.len(), nanos));
    }
    files.sort();
    let mut h = DefaultHasher::new();
    files.hash(&mut h);
    h.finish()
}

impl CheckLog {
    /// A log that also looks at the code in `workspace` when a check ends and when the job is
    /// sealed: a check does not cover code that was rewritten after it, however it happened.
    pub fn with_workspace(workspace: &Path) -> Self {
        let log = Self::default();
        log.lock().workspace = Some(workspace.to_path_buf());
        log
    }

    fn current_fingerprint(&self) -> Option<u64> {
        let ws = self.lock().workspace.clone()?;
        Some(fingerprint(&ws))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LogState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A file was written successfully (any file: what a check said before it no longer covers
    /// the result). Only a code file makes a "Checks" line necessary.
    pub fn note_write(&self, path: &str) {
        let mut s = self.lock();
        s.seq += 1;
        s.last_write = Some(s.seq);
        if is_code_path(path) {
            s.code_written = true;
        }
    }

    /// A formatter or an automatic fix ran: files changed, and they are code.
    pub fn note_code_write(&self) {
        let mut s = self.lock();
        s.seq += 1;
        s.last_write = Some(s.seq);
        s.code_written = true;
    }

    /// A check ran under `key` (its command and folder) and said `report`. Returns the number
    /// its full output can be read with.
    pub fn note_check(&self, key: &str, report: &CheckReport) -> u32 {
        let fingerprint = self.current_fingerprint().unwrap_or(0);
        let mut s = self.lock();
        s.seq += 1;
        let seq = s.seq;
        // A formatter's result is not a check: only its writes count.
        if report.kind != CheckKind::Fix {
            s.entries.insert(
                key.to_owned(),
                Entry {
                    seq,
                    outcome: report.outcome,
                    kind: report.kind,
                    headline: report.headline.clone(),
                    tests: report.tests,
                    scoped: report.scoped,
                    fingerprint,
                },
            );
        }
        s.next_log += 1;
        let n = s.next_log;
        s.logs
            .push((n, report.headline.clone(), report.full_log.clone()));
        if s.logs.len() > MAX_KEPT_LOGS {
            s.logs.remove(0);
        }
        n
    }

    /// The full output of check number `n` (the latest when `None`): its first line and text.
    pub fn log(&self, n: Option<u32>) -> Option<(u32, String, String)> {
        let s = self.lock();
        match n {
            Some(n) => s.logs.iter().find(|l| l.0 == n).cloned(),
            None => s.logs.last().cloned(),
        }
    }

    /// Where the job stands.
    pub fn state(&self) -> CheckState {
        let now = self.current_fingerprint();
        let s = self.lock();
        if !s.code_written {
            return CheckState::NoCode;
        }
        let last_write = s.last_write.unwrap_or(0);
        let mut all: Vec<&Entry> = s.entries.values().collect();
        all.sort_by_key(|e| e.seq);
        if all.is_empty() {
            return CheckState::NotRun;
        }
        // A check covers the code only if nothing was written after it and the code still looks
        // as it did when the check ended.
        let current: Vec<&&Entry> = all
            .iter()
            .filter(|e| e.seq > last_write && now.is_none_or(|n| n == e.fingerprint))
            .collect();
        if current.is_empty() {
            return CheckState::Stale(all.iter().map(|e| e.headline.clone()).collect());
        }
        let problem = current.iter().any(|e| e.outcome.is_problem());
        // Only tests that ran and passed, over the whole suite, let the model's own words about
        // the code through: a build, a program that ran, or a single test says less.
        let proven = current.iter().any(|e| {
            e.kind == CheckKind::Test
                && e.outcome == CheckOutcome::Passed
                && e.tests >= 1
                && !e.scoped
        });
        CheckState::Checked {
            lines: current.iter().map(|e| e.headline.clone()).collect(),
            verified: proven && !problem,
            problem,
        }
    }
}

impl CheckState {
    /// The last line of the job summary: `None` when no code was written.
    pub fn line(&self) -> Option<String> {
        Some(match self {
            CheckState::NoCode => return None,
            CheckState::NotRun => format!("{CHECKS_PREFIX} not run"),
            CheckState::Stale(earlier) => format!(
                "{CHECKS_PREFIX} not run on the final version (earlier: {})",
                earlier.join("; ")
            ),
            CheckState::Checked { lines, .. } => format!("{CHECKS_PREFIX} {}", lines.join("; ")),
        })
    }

    /// Whether the code was checked and passed (or there is no code): what may be said about it
    /// working.
    pub fn verified(&self) -> bool {
        matches!(
            self,
            CheckState::NoCode | CheckState::Checked { verified: true, .. }
        )
    }

    /// Whether a check on the final version found a problem.
    pub fn problem(&self) -> bool {
        matches!(self, CheckState::Checked { problem: true, .. })
    }
}

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    #[allow(clippy::expect_used)] // literal patterns, exercised by the tests
    cell.get_or_init(|| Regex::new(pattern).expect("static regex"))
}

/// `summary` split into the text and its last `Checks:` line, if it ends with one.
pub fn split_checks_line(summary: &str) -> (&str, Option<&str>) {
    let trimmed = summary.trim_end();
    match trimmed.rsplit_once('\n') {
        Some((body, last)) if last.trim_start().starts_with(CHECKS_PREFIX) => {
            (body.trim_end(), Some(last.trim()))
        }
        None if trimmed.trim_start().starts_with(CHECKS_PREFIX) => ("", Some(trimmed.trim())),
        _ => (trimmed, None),
    }
}

/// Sentences of `text`, ending at `.`, `!` or `?` before a space (so `test_x.py` stays whole) or
/// at a line break.
fn sentences(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let end = match c {
            '\n' => true,
            '.' | '!' | '?' => chars.peek().is_none_or(|(_, n)| n.is_whitespace()),
            _ => false,
        };
        if end {
            out.push(&text[start..i + c.len_utf8()]);
            start = i + c.len_utf8();
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// Whether `sentence` is a "Checks:" statement of the model's: "Checks: ...", "**Check:** ...",
/// "- checks : ..." (any case, with list marks or bold around it).
fn is_checks_statement(sentence: &str) -> bool {
    static CHECKS: OnceLock<Regex> = OnceLock::new();
    re(&CHECKS, r"(?i)^[\s\W]*checks?\s*:").is_match(sentence)
}

/// `text` without any sentence or line that is a "Checks:" statement. Only the code's own last
/// line may say that.
pub fn strip_checks_lines(text: &str) -> String {
    let kept: String = sentences(text)
        .into_iter()
        .filter(|s| !is_checks_statement(s))
        .collect();
    kept.trim().to_owned()
}

/// Whether `sentence` says that tests passed or that code builds or works.
fn claims_checked(sentence: &str) -> bool {
    static CLAIM: OnceLock<Regex> = OnceLock::new();
    static NEGATED: OnceLock<Regex> = OnceLock::new();
    let claim = re(
        &CLAIM,
        r"(?i)\b(?:tests?|test suite|checks?|builds?)\b[^.!?\n]{0,40}\b(?:pass(?:es|ed|ing)?|succe\w+|green)\b|\b(?:compiles?|compiled|builds?|built)\b[^.!?\n]{0,20}\b(?:successfully|cleanly|without (?:any )?(?:errors?|warnings?)|fine)\b|\b(?:everything|all)\b[^.!?\n]{0,20}\b(?:works?|passes|passing|green)\b|\b(?:runs?|works?)\s+(?:correctly|fine|perfectly|as expected)\b|\b(?:it|this|the (?:code|program|script|app))\s+(?:now\s+)?(?:works|runs)\b",
    );
    let negated = re(
        &NEGATED,
        r"(?i)\b(?:not|no|never|cannot|unable|untested|fail(?:s|ed|ing)?)\b|n't",
    );
    claim.is_match(sentence) && !negated.is_match(sentence)
}

/// `text` without the sentences that claim tests passed or code works: next to a real check, the
/// "Checks:" line is the only statement about it.
pub fn strip_claims(text: &str) -> String {
    sentences(text)
        .into_iter()
        .filter(|s| !claims_checked(s))
        .collect::<String>()
        .trim()
        .to_owned()
}

/// A job summary and the model's own words about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sealed {
    /// What is spoken: ends with the line made by code when code was written.
    pub summary: String,
    /// The model's text, kept for the notification only (as unverified) when it could not be
    /// trusted next to the checks.
    pub detail: Option<String>,
}

/// The job summary, sealed. `model` is what the model said, `code_body` the same said by code
/// alone (what files were written). With no code written the model's text is kept. With code:
/// if the final version passed a check, the model's text is kept without any claim about tests
/// or working; otherwise it is replaced by `code_body`, and the model's text goes to `detail`.
/// Any "Checks:" statement of the model's is removed, and the line made by code is added.
pub fn seal_summary(model: &str, state: &CheckState, code_body: &str) -> Sealed {
    let model = strip_checks_lines(model);
    let Some(line) = state.line() else {
        let summary = if model.is_empty() {
            code_body.to_owned()
        } else {
            model
        };
        return Sealed {
            summary,
            detail: None,
        };
    };
    if state.verified() {
        let kept = strip_claims(&model);
        let body = if kept.is_empty() { code_body } else { &kept };
        return Sealed {
            summary: format!("{body}\n{line}"),
            detail: None,
        };
    }
    let detail = (!model.is_empty() && model != code_body).then_some(model);
    Sealed {
        summary: format!("{code_body}\n{line}"),
        detail,
    }
}
