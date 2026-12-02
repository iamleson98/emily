//! `run_check`, part 1: turning a command line into a [`Plan`], or refusing it.
//!
//! There is no shell anywhere. The command is split into words by code ([`split_command`]) and
//! only a list of build, test, format and run programs is accepted. Because nothing ever
//! interprets the words, a character that a shell would treat specially is plain text inside
//! quotes (`pytest -k "a and (b or c)"` works); unquoted, such a character is refused, since
//! the model almost certainly meant a pipe or a second command and running something else
//! silently would be wrong. Line breaks and null characters are refused everywhere: a command
//! is one line.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use super::platform_paths::{canonicalize, path_starts_with};

/// Longest label kept, in characters.
const MAX_LABEL_CHARS: usize = 60;
/// Default time limit of one check.
pub const DEFAULT_TIMEOUT_SECS: u64 = 180;
/// Longest time limit a call may ask for.
pub const MAX_TIMEOUT_SECS: u64 = 600;
/// Longest input a program may be given on stdin.
pub const MAX_STDIN_BYTES: usize = 64 * 1024;

// ---------------------------------------------------------------------------------------------
// Splitting the command
// ---------------------------------------------------------------------------------------------

/// Characters a shell would treat specially. Refused when unquoted and not escaped.
const SHELL_CHARS: &[char] = &[';', '|', '&', '>', '<', '$', '`', '(', ')'];

fn describe_char(c: char) -> String {
    match c {
        '\n' | '\r' => "a line break".into(),
        '\0' => "a null character".into(),
        c => format!("`{c}`"),
    }
}

/// Split `command` into words: spaces separate words, single quotes keep everything, double
/// quotes keep everything except `\"` and `\\`, a backslash outside quotes escapes the next
/// character. No expansion of any kind happens. Line breaks and null characters are refused
/// anywhere, and an unquoted, unescaped character from [`SHELL_CHARS`] is refused.
pub(crate) fn split_command(command: &str) -> Result<Vec<String>, String> {
    if let Some(c) = command
        .chars()
        .find(|c| matches!(c, '\n' | '\r' | '\0') || c.is_control() && *c != '\t')
    {
        return Err(format!(
            "{} is not allowed: a command is one line",
            describe_char(c)
        ));
    }
    let unterminated = || "the command has an unclosed quote".to_owned();
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(ch) => cur.push(ch),
                        None => return Err(unterminated()),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(e @ ('"' | '\\')) => cur.push(e),
                            Some(e) => {
                                cur.push('\\');
                                cur.push(e);
                            }
                            None => return Err(unterminated()),
                        },
                        Some(ch) => cur.push(ch),
                        None => return Err(unterminated()),
                    }
                }
            }
            '\\' => {
                in_word = true;
                match chars.next() {
                    Some(e) => cur.push(e),
                    None => return Err("the command ends with a backslash".into()),
                }
            }
            c if SHELL_CHARS.contains(&c) => {
                return Err(format!(
                    "{} is not allowed outside quotes: there is no shell here, so no pipes, \
                     redirects, `&&`, `;` or `$(...)`. Give one program with plain arguments \
                     (quote an argument that really contains the character)",
                    describe_char(c)
                ));
            }
            c => {
                in_word = true;
                cur.push(c);
            }
        }
    }
    if in_word {
        words.push(cur);
    }
    Ok(words)
}

// ---------------------------------------------------------------------------------------------
// The plan
// ---------------------------------------------------------------------------------------------

/// How the output of a check is read for counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Parser {
    CargoTest,
    CargoBuild,
    Clippy,
    Fmt,
    Pytest,
    Unittest,
    /// jest, vitest, mocha, bun, `node --test` (also behind npm, pnpm and yarn).
    Js,
    GoTest,
    /// `make test`: whichever known runner's summary is in the output.
    Auto,
    /// `gofmt -l` / `-d`: exit 0 whether or not it listed files, so only empty output passes.
    GofmtCheck,
    /// Anything else: passed or failed by exit status.
    Plain,
}

/// What a command is for. It decides what its result can prove.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckKind {
    /// Runs tests.
    Test,
    /// Compiles, type-checks or lints.
    Build,
    /// Runs a program or script: it ran, nothing more.
    Run,
    /// Changes files (a formatter, an automatic fix): counts as a write.
    Fix,
}

/// A command that passed the allowlist, ready to run.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    /// What it is called in results: "cargo test", "npm run build".
    pub label: String,
    pub(crate) parser: Parser,
    /// What it is for.
    pub kind: CheckKind,
    /// The program: a bare name found on `PATH`, or an absolute path.
    pub program: String,
    /// Its arguments.
    pub args: Vec<String>,
    /// The working folder (canonical, inside the workspace).
    pub cwd: PathBuf,
    /// The workspace (canonical).
    pub workspace: PathBuf,
    /// Time limit of the run.
    pub timeout: Duration,
    /// Input given to the program, if any.
    pub stdin: Option<Vec<u8>>,
    /// The whole command (every word), which names the check: two commands that differ in any
    /// word are two checks.
    pub key: String,
    /// Whether it runs only a part (a test name, a file, a filter): its result says nothing
    /// about the rest.
    pub scoped: bool,
}

const ALLOWED_SUMMARY: &str = "run_check runs only build, test, format and run commands: cargo check|test|build|clippy|fmt|run, \
     pytest, python3 <file> or python3 -m pytest|unittest|py_compile, npm|pnpm|yarn test or run \
     build|lint|test|typecheck, node <file>, npx tsc|eslint|vitest|jest|prettier (already \
     installed), tsc, go build|test|vet|run|fmt, gofmt, make test|check|build, \
     ruff, mypy, bun test";

pub(crate) fn allowed_summary() -> &'static str {
    ALLOWED_SUMMARY
}

fn refuse(what: &str) -> String {
    format!("{what}. {ALLOWED_SUMMARY}.")
}

/// Check `command` against the allowlist and the working folder `cwd` (relative to, and inside,
/// `workspace`). Reads the file system (to canonicalise folders and find the files and tools the
/// command names), never runs anything.
pub fn plan_check(command: &str, cwd: Option<&str>, workspace: &Path) -> Result<Plan, String> {
    let words = split_command(command)?;
    if words.is_empty() {
        return Err("the command is empty".into());
    }
    let ws = canonicalize(workspace)
        .map_err(|e| format!("the workspace folder cannot be opened: {e}"))?;
    let cwd = match cwd {
        None | Some("" | ".") => ws.clone(),
        Some(c) => {
            let joined = if Path::new(c).is_absolute() {
                PathBuf::from(c)
            } else {
                ws.join(c)
            };
            let real = canonicalize(&joined)
                .map_err(|_| format!("the working folder `{c}` does not exist"))?;
            if !path_starts_with(&real, &ws) {
                return Err("the working folder must be inside the workspace".into());
            }
            if !real.is_dir() {
                return Err(format!("`{c}` is not a folder"));
            }
            real
        }
    };
    check_args(&words[0], &words[1..], &cwd, &ws)?;
    let mut plan = plan_words(&words, &cwd, &ws)?;
    plan.cwd = cwd;
    plan.workspace = ws;
    plan.key = words.join(" ");
    let chosen = selections(&words);
    if !chosen.is_empty() && plan.kind == CheckKind::Test {
        plan.scoped = true;
        let label = format!("{} {}", plan.label, chosen.join(" "));
        plan.label = cap_label(label);
    }
    Ok(plan)
}

/// `arg` without its leading dashes, when it is an option (`-exec` and `--exec` are the same).
fn option_name(arg: &str) -> Option<&str> {
    let name = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'))?;
    Some(name.split_once('=').map_or(name, |(n, _)| n))
}

/// Options that would make a check run nothing, list instead of run, print instead of act, or
/// always succeed: the result would say "passed" about work that was not done.
fn hollow_option(program: &str, name: &str) -> bool {
    matches!(
        name,
        "help"
            | "h"
            | "version"
            | "V"
            | "no-run"
            | "co"
            | "listTests"
            | "passWithNoTests"
            | "exit-zero"
            | "dry-run"
            | "if-present"
            | "ignore-scripts"
            | "show-settings"
            | "show-files"
            | "showConfig"
            | "print-config"
            | "init"
    ) || name.starts_with("collect")
        || name.starts_with("list")
        // `go build -n` prints the commands; `tsc -v` prints the version.
        || (program == "go" && name == "n")
        || (program == "tsc" && name == "v")
}

/// Arguments may not reach outside the workspace (no `..`, no `~`, an absolute path only inside
/// it; an argument naming an existing file or folder must really be inside, links followed), and
/// may not be an option that makes the check hollow.
fn check_args(program: &str, args: &[String], cwd: &Path, ws: &Path) -> Result<(), String> {
    for arg in args {
        if let Some(name) = option_name(arg)
            && hollow_option(program, name)
        {
            return Err(refuse(&format!(
                "`{arg}` would only list or print, not check anything"
            )));
        }
        let value = match (arg.starts_with('-'), arg.split_once('=')) {
            (true, Some((_, v))) => v,
            (true, None) => continue,
            (false, _) => arg.as_str(),
        };
        if value.starts_with('~') {
            return Err(format!("`{arg}`: paths with ~ are not allowed"));
        }
        let path = Path::new(value);
        if path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(format!("`{arg}`: `..` paths are not allowed"));
        }
        if path.is_absolute() && !path_starts_with(path, ws) {
            return Err(format!(
                "`{arg}`: absolute paths must be inside the workspace"
            ));
        }
        // Where it really leads: the nearest part that exists, with links followed.
        let mut probe = Some(cwd.join(path));
        let real = loop {
            match probe {
                Some(p) if p.as_os_str().is_empty() => break None,
                Some(p) => match canonicalize(&p) {
                    Ok(real) => break Some(real),
                    Err(_) => probe = p.parent().map(Path::to_path_buf),
                },
                None => break None,
            }
        };
        if !value.is_empty()
            && let Some(real) = real
            && !path_starts_with(&real, ws)
        {
            return Err(format!(
                "`{arg}` leads outside the workspace (through a link); that is not allowed"
            ));
        }
    }
    Ok(())
}

fn plan(
    label: impl Into<String>,
    parser: Parser,
    kind: CheckKind,
    program: &str,
    args: Vec<String>,
) -> Plan {
    Plan {
        label: cap_label(label.into()),
        parser,
        kind,
        program: program.to_owned(),
        args,
        cwd: PathBuf::new(),
        workspace: PathBuf::new(),
        timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
        stdin: None,
        key: String::new(),
        scoped: false,
    }
}

fn cap_label(label: String) -> String {
    if label.chars().count() > MAX_LABEL_CHARS {
        let cut: String = label.chars().take(MAX_LABEL_CHARS - 1).collect();
        format!("{cut}\u{2026}")
    } else {
        label
    }
}

/// How many words of the command (the program included) name what it does, so what follows
/// are its own arguments.
fn lead_words(words: &[String]) -> usize {
    let sub = words.get(1).map(String::as_str);
    match words[0].as_str() {
        "pytest" | "tsc" | "mypy" | "gofmt" => 1,
        "npm" | "pnpm" | "yarn" if sub == Some("run") => 3,
        "python3" | "python" if sub == Some("-m") => 3,
        _ => 2,
    }
}

/// Arguments that change how a test run looks or runs, not which tests it runs.
fn neutral_argument(arg: &str, previous: Option<&str>) -> bool {
    matches!(
        arg,
        "-q" | "-v"
            | "-vv"
            | "--verbose"
            | "--quiet"
            | "--release"
            | "--workspace"
            | "--all"
            | "--all-features"
            | "--no-fail-fast"
            | "--nocapture"
            | "-s"
            | "-race"
            | "-count=1"
            | "--ci"
            | "--"
            | "."
            | "./"
            | "./..."
            | "run"
            | "discover"
            | "-j"
            | ""
    ) || arg.starts_with("--tb=")
        || arg.starts_with("--color=")
        || arg
            .strip_prefix("-j")
            .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
        // The number after `-j`.
        || (previous == Some("-j") && arg.chars().all(|c| c.is_ascii_digit()))
}

/// What narrows a test run: every argument that is not on the neutral list (so `--lib`, `-p x`,
/// `-k parse`, `-run TestX`, `-short`, `--onlyChanged`, `-- --ignored`, a test name or a path
/// all count). A run with none is the whole suite.
fn selections(words: &[String]) -> Vec<&str> {
    let lead = lead_words(words).min(words.len());
    let mut out = Vec::new();
    let mut previous: Option<&str> = None;
    for w in &words[lead..] {
        if !neutral_argument(w, previous) {
            out.push(w.as_str());
        }
        previous = Some(w.as_str());
    }
    out
}

fn rest(words: &[String], from: usize) -> Vec<String> {
    words[from.min(words.len())..].to_vec()
}

/// Whether any of `args` is the option `name` (`--name`, `-name`, `--name=value`).
fn has_option(args: &[String], names: &[&str]) -> bool {
    args.iter()
        .any(|a| option_name(a).is_some_and(|n| names.contains(&n)))
}

/// The program `name` from a `.venv/bin` in the working folder or the workspace, else the bare
/// name.
fn venv_program(cwd: &Path, ws: &Path, name: &str) -> String {
    for dir in [cwd, ws] {
        let bin = dir.join(".venv/bin").join(name);
        if bin.is_file() {
            return bin.to_string_lossy().into_owned();
        }
    }
    name.to_owned()
}

fn plan_words(words: &[String], cwd: &Path, ws: &Path) -> Result<Plan, String> {
    let program = words[0].as_str();
    let sub = words.get(1).map(String::as_str);
    use CheckKind::{Build, Fix, Test};
    match program {
        "cargo" => plan_cargo(words),
        "pytest" => Ok(plan(
            "pytest",
            Parser::Pytest,
            Test,
            &venv_program(cwd, ws, "pytest"),
            rest(words, 1),
        )),
        "python3" | "python" => plan_python(words, cwd, ws),
        "npm" | "pnpm" | "yarn" => plan_package_manager(words),
        "node" => plan_node(words, cwd, ws),
        "npx" => plan_npx(words, cwd, ws),
        "tsc" => Ok(plan("tsc", Parser::Plain, Build, "tsc", rest(words, 1))),
        "go" => plan_go(words),
        "gofmt" => {
            if has_option(words, &["w"]) {
                Ok(plan(
                    "gofmt -w",
                    Parser::Plain,
                    Fix,
                    "gofmt",
                    rest(words, 1),
                ))
            } else if has_option(words, &["l", "d"]) {
                Ok(plan(
                    "gofmt",
                    Parser::GofmtCheck,
                    Build,
                    "gofmt",
                    rest(words, 1),
                ))
            } else {
                Err(refuse("gofmt needs -w (rewrite), -l or -d (check)"))
            }
        }
        "make" => plan_make(words),
        "ruff" => match sub {
            Some("check") => {
                let fixes = has_option(words, &["fix", "fix-only", "unsafe-fixes", "add-noqa"]);
                let kind = if fixes { Fix } else { Build };
                let label = if fixes {
                    "ruff check --fix"
                } else {
                    "ruff check"
                };
                Ok(plan(
                    label,
                    Parser::Plain,
                    kind,
                    &venv_program(cwd, ws, "ruff"),
                    rest(words, 1),
                ))
            }
            Some("format") => {
                let checks = has_option(words, &["check", "diff"]);
                let (kind, label) = if checks {
                    (Build, "ruff format --check")
                } else {
                    (Fix, "ruff format")
                };
                Ok(plan(
                    label,
                    Parser::Plain,
                    kind,
                    &venv_program(cwd, ws, "ruff"),
                    rest(words, 1),
                ))
            }
            _ => Err(refuse("only ruff check and ruff format are allowed")),
        },
        "mypy" => {
            if has_option(words, &["install-types"]) {
                return Err(refuse("mypy --install-types downloads packages"));
            }
            Ok(plan(
                "mypy",
                Parser::Plain,
                Build,
                &venv_program(cwd, ws, "mypy"),
                rest(words, 1),
            ))
        }
        "bun" => match sub {
            Some("test") => Ok(plan("bun test", Parser::Js, Test, "bun", rest(words, 1))),
            _ => Err(refuse("only bun test is allowed")),
        },
        other => Err(refuse(&format!("`{other}` is not an allowed command"))),
    }
}

fn plan_cargo(words: &[String]) -> Result<Plan, String> {
    use CheckKind::{Build, Fix, Run, Test};
    let args = rest(words, 1);
    if args.first().is_some_and(|a| a.starts_with('+')) {
        return Err(refuse("choosing a toolchain with +name is not allowed"));
    }
    if has_option(&args, &["config"]) || args.iter().any(|a| a.starts_with("-Z")) {
        return Err(refuse("cargo --config and -Z are not allowed"));
    }
    match args.first().map(String::as_str) {
        Some("test") => Ok(plan("cargo test", Parser::CargoTest, Test, "cargo", args)),
        Some(s @ ("check" | "build")) => Ok(plan(
            format!("cargo {s}"),
            Parser::CargoBuild,
            Build,
            "cargo",
            args.clone(),
        )),
        Some("clippy") if has_option(&args, &["fix"]) => Ok(plan(
            "cargo clippy --fix",
            Parser::Clippy,
            Fix,
            "cargo",
            args,
        )),
        Some("clippy") => Ok(plan("cargo clippy", Parser::Clippy, Build, "cargo", args)),
        Some("fmt") if has_option(&args, &["check"]) => {
            Ok(plan("cargo fmt --check", Parser::Fmt, Build, "cargo", args))
        }
        Some("fmt") => Ok(plan("cargo fmt", Parser::Plain, Fix, "cargo", args)),
        Some("run") => Ok(plan("cargo run", Parser::CargoBuild, Run, "cargo", args)),
        _ => Err(refuse(
            "only cargo check, test, build, clippy, fmt and run are allowed",
        )),
    }
}

fn plan_go(words: &[String]) -> Result<Plan, String> {
    use CheckKind::{Build, Fix, Run, Test};
    let sub = words.get(1).map(String::as_str);
    if has_option(words, &["exec", "toolexec", "overlay", "modfile"]) {
        return Err(refuse(
            "go -exec, -toolexec, -overlay and -modfile are not allowed",
        ));
    }
    match sub {
        Some("test") => {
            if has_option(words, &["c", "o"]) {
                return Err(refuse("go test -c builds a binary and runs nothing"));
            }
            Ok(plan("go test", Parser::GoTest, Test, "go", rest(words, 1)))
        }
        Some(s @ ("build" | "vet")) => Ok(plan(
            format!("go {s}"),
            Parser::Plain,
            Build,
            "go",
            rest(words, 1),
        )),
        Some("run") => Ok(plan("go run", Parser::Plain, Run, "go", rest(words, 1))),
        Some("fmt") => Ok(plan("go fmt", Parser::Plain, Fix, "go", rest(words, 1))),
        _ => Err(refuse("only go build, test, vet, run and fmt are allowed")),
    }
}

/// The first non-flag word after the program, flags before it limited to `ok_flags`.
fn script_file(
    words: &[String],
    ok_flags: &[&str],
    exts: &[&str],
    cwd: &Path,
    ws: &Path,
) -> Result<(usize, String), String> {
    let mut at = 1;
    while let Some(w) = words.get(at) {
        if w.starts_with('-') {
            if !ok_flags.contains(&w.as_str()) {
                return Err(refuse(&format!("`{w}` is not allowed here")));
            }
            at += 1;
        } else {
            break;
        }
    }
    let Some(file) = words.get(at) else {
        return Err(refuse(&format!(
            "{} needs a script file in the workspace",
            words[0]
        )));
    };
    let ext_ok = Path::new(file)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| exts.contains(&e.to_ascii_lowercase().as_str()));
    if !ext_ok {
        return Err(refuse(&format!(
            "`{file}` is not a script file ({})",
            exts.join(", ")
        )));
    }
    let real = canonicalize(&cwd.join(file))
        .map_err(|_| format!("the script `{file}` does not exist in the working folder"))?;
    if !path_starts_with(&real, ws) || !real.is_file() {
        return Err("the script must be a file inside the workspace".into());
    }
    Ok((at, file.clone()))
}

fn plan_python(words: &[String], cwd: &Path, ws: &Path) -> Result<Plan, String> {
    use CheckKind::{Run, Test};
    let program = words[0].as_str();
    let exe = venv_program(cwd, ws, program);
    if words.get(1).map(String::as_str) == Some("-m") {
        return match words.get(2).map(String::as_str) {
            Some(m @ ("pytest" | "unittest" | "py_compile")) => {
                if m == "py_compile" && !words[3..].iter().any(|w| !w.starts_with('-')) {
                    return Err(refuse("python3 -m py_compile needs a file to compile"));
                }
                let (parser, kind) = match m {
                    "pytest" => (Parser::Pytest, Test),
                    "unittest" => (Parser::Unittest, Test),
                    _ => (Parser::Plain, CheckKind::Build),
                };
                Ok(plan(
                    format!("{program} -m {m}"),
                    parser,
                    kind,
                    &exe,
                    rest(words, 1),
                ))
            }
            _ => Err(refuse("only python3 -m pytest, unittest or py_compile")),
        };
    }
    let (_, file) = script_file(
        words,
        &["-u", "-B", "-O", "-I", "-E", "-s", "-S", "-q"],
        &["py"],
        cwd,
        ws,
    )?;
    Ok(plan(
        format!("{program} {file}"),
        Parser::Plain,
        Run,
        &exe,
        rest(words, 1),
    ))
}

fn plan_node(words: &[String], cwd: &Path, ws: &Path) -> Result<Plan, String> {
    if words.get(1).map(String::as_str) == Some("--test") {
        return Ok(plan(
            "node --test",
            Parser::Js,
            CheckKind::Test,
            "node",
            rest(words, 1),
        ));
    }
    let (_, file) = script_file(words, &[], &["js", "mjs", "cjs"], cwd, ws)?;
    Ok(plan(
        format!("node {file}"),
        Parser::Plain,
        CheckKind::Run,
        "node",
        rest(words, 1),
    ))
}

fn plan_package_manager(words: &[String]) -> Result<Plan, String> {
    let program = words[0].as_str();
    let args = rest(words, 1);
    let script = match args.first().map(String::as_str) {
        Some("test") => "test".to_owned(),
        Some("run") => match args.get(1).map(String::as_str) {
            Some(s @ ("build" | "lint" | "test" | "typecheck")) => s.to_owned(),
            _ => {
                return Err(refuse(&format!(
                    "only {program} run build, lint, test or typecheck is allowed"
                )));
            }
        },
        _ => {
            return Err(refuse(&format!(
                "only {program} test and {program} run build|lint|test|typecheck are allowed"
            )));
        }
    };
    if has_option(&args, &["watch", "watchAll", "w", "script-shell"]) {
        return Err(refuse("watch mode never ends"));
    }
    let label = if args[0] == "run" {
        format!("{program} run {script}")
    } else {
        format!("{program} test")
    };
    let (parser, kind) = if script == "test" {
        (Parser::Js, CheckKind::Test)
    } else {
        (Parser::Plain, CheckKind::Build)
    };
    Ok(plan(label, parser, kind, program, args))
}

/// `node_modules/.bin/<name>` in `cwd` or a folder above it, up to the workspace.
fn local_bin(cwd: &Path, ws: &Path, name: &str) -> Option<PathBuf> {
    let mut dir = Some(cwd);
    while let Some(d) = dir {
        if !path_starts_with(d, ws) {
            return None;
        }
        let bin = d.join("node_modules").join(".bin").join(name);
        if bin.exists() {
            return Some(bin);
        }
        dir = d.parent();
    }
    None
}

fn plan_npx(words: &[String], cwd: &Path, ws: &Path) -> Result<Plan, String> {
    let Some(tool) = words
        .get(1)
        .map(String::as_str)
        .filter(|t| ["tsc", "eslint", "vitest", "jest", "prettier"].contains(t))
    else {
        return Err(refuse(
            "only npx tsc, eslint, vitest, jest or prettier are allowed",
        ));
    };
    let args = rest(words, 2);
    if has_option(&args, &["watch", "watchAll", "w", "ui"]) {
        return Err(refuse("watch mode never ends"));
    }
    let Some(bin) = local_bin(cwd, ws, tool) else {
        return Err(format!(
            "npx {tool} is not installed in this project (no node_modules/.bin/{tool}); run_check \
             never installs anything. Tell the user the dependencies must be installed first."
        ));
    };
    // Prettier without --check or --write only prints the formatted text.
    if tool == "prettier" && !has_option(&args, &["check", "write", "c", "w", "l"]) {
        return Err(refuse("prettier needs --check, or --write to fix"));
    }
    let (parser, kind) = match tool {
        "vitest" | "jest" => (Parser::Js, CheckKind::Test),
        "eslint" if has_option(&args, &["fix"]) => (Parser::Plain, CheckKind::Fix),
        "prettier" if has_option(&args, &["write", "w"]) => (Parser::Plain, CheckKind::Fix),
        _ => (Parser::Plain, CheckKind::Build),
    };
    Ok(plan(
        format!("npx {tool}"),
        parser,
        kind,
        &bin.to_string_lossy(),
        args,
    ))
}

fn plan_make(words: &[String]) -> Result<Plan, String> {
    let Some(target @ ("test" | "check" | "build")) = words.get(1).map(String::as_str) else {
        return Err(refuse(
            "only make test, make check and make build are allowed",
        ));
    };
    let mut args = vec![target.to_owned()];
    let mut it = words[2..].iter().peekable();
    while let Some(a) = it.next() {
        let ok = matches!(a.as_str(), "-k" | "-s" | "-j")
            || a.strip_prefix("-j")
                .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
        if !ok {
            return Err(refuse(&format!("make option `{a}` is not allowed")));
        }
        args.push(a.clone());
        if a == "-j"
            && let Some(n) = it.peek()
            && n.chars().all(|c| c.is_ascii_digit())
        {
            args.push((*n).clone());
            it.next();
        }
    }
    let kind = if target == "build" {
        CheckKind::Build
    } else {
        CheckKind::Test
    };
    let parser = if target == "build" {
        Parser::Plain
    } else {
        Parser::Auto
    };
    Ok(plan(format!("make {target}"), parser, kind, "make", args))
}

/// The project's own check, when one is obvious: `cargo test`, `npm test` (a real test script),
/// `go test ./...`, `pytest`.
pub fn detect_check_command(dir: &Path) -> Option<&'static str> {
    if dir.join("Cargo.toml").is_file() {
        return Some("cargo test");
    }
    if let Ok(text) = std::fs::read_to_string(dir.join("package.json"))
        && let Ok(json) = serde_json::from_str::<Value>(&text)
        && let Some(script) = json.pointer("/scripts/test").and_then(Value::as_str)
        && !script.contains("no test specified")
    {
        return Some("npm test");
    }
    if dir.join("go.mod").is_file() {
        return Some("go test ./...");
    }
    if dir.join("pyproject.toml").is_file() || dir.join("pytest.ini").is_file() {
        return Some("pytest");
    }
    None
}
