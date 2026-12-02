//! `run_check`, part 2: reading what a run produced, without ever claiming more than it proved.
//!
//! The first line of a result is made here, by code, from the exit status and (for the runners
//! it knows) the summary line: "cargo test: passed (54 tests)", "pytest: failed (2 of 54 tests
//! failed)", "cargo build: failed to compile", "go run: ran (exit 0)". A test run that ran no
//! tests is never "passed". Counts are only given when a summary line was parsed.

use std::sync::OnceLock;

use regex::Regex;

use super::check_plan::{CheckKind, Parser, Plan};
use super::coding_agent::tail_chars;
use super::run_check::{End, RunOutput};

/// Characters of output kept from the end. A tool result is cut at 8,000 characters in all, so
/// the tail, the failure section and the headline together stay below that.
pub(crate) const OUTPUT_TAIL_CHARS: usize = 5000;
/// Characters of the runner-specific failure section.
const FAILURE_CHARS: usize = 2000;
/// Characters of early error lines added when the tail cuts them off and no failure section was
/// found.
const ERROR_HEAD_CHARS: usize = 1000;
/// Longest single early error line, in characters.
const ERROR_LINE_CHARS: usize = 240;
/// What the check tells when dependencies are missing and the network is closed.
const NEEDS_FETCH_NOTE: &str = "Dependencies need downloading; ask the user to allow a fetch. \
     This check runs with no internet, so it cannot download them.";
/// What the check tells when the sandbox stopped the program.
const BLOCKED_NOTE: &str = "The sandbox stopped something the program tried (\"Operation not \
     permitted\"): it has no internet and may write only inside the workspace. That is not \
     necessarily a bug in the code.";

/// What a finished check says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckOutcome {
    /// It ran and passed (tests ran, or the build succeeded).
    Passed,
    /// It ran and failed.
    Failed,
    /// The time limit stopped it.
    TimedOut,
    /// A test command ran, but no test was run (or none was reported).
    NoTests,
    /// A program ran, or a formatter finished: nothing is proven about the code.
    Ran,
    /// The sandbox stopped it: not a code failure, but nothing is proven either.
    Blocked,
}

impl CheckOutcome {
    /// Whether the check found a problem, or could not tell: the job is not verified.
    pub fn is_problem(self) -> bool {
        matches!(
            self,
            CheckOutcome::Failed | CheckOutcome::TimedOut | CheckOutcome::Blocked
        )
    }
}

/// The result of a check.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckReport {
    /// The first line: "cargo test: passed (54 tests)".
    pub headline: String,
    /// The whole result: the headline, notes and the shaped output.
    pub text: String,
    /// How it went.
    pub outcome: CheckOutcome,
    /// What the command was for.
    pub kind: CheckKind,
    /// Tests that passed, when a summary line said so.
    pub tests: u64,
    /// The whole output as kept (start and end of very long output).
    pub full_log: String,
    /// Whether `text` shows only part of the output.
    pub cut: bool,
    /// Whether it ran only a part of the work (a test name, a file).
    pub scoped: bool,
}

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    #[allow(clippy::expect_used)] // literal patterns, exercised by the tests
    cell.get_or_init(|| Regex::new(pattern).expect("static regex"))
}

/// The output without ANSI colour codes.
pub(crate) fn strip_ansi(text: &str) -> String {
    static ANSI: OnceLock<Regex> = OnceLock::new();
    re(&ANSI, r"\x1b\[[0-9;?]*[A-Za-z]")
        .replace_all(text, "")
        .into_owned()
}

/// Test counts read from a runner's summary line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Counts {
    pub passed: u64,
    pub failed: u64,
    pub errors: u64,
}

fn num(s: &str) -> u64 {
    s.parse().unwrap_or(0)
}

/// `cargo test`: the sum of every `test result:` line (one per test binary and doc-test run).
pub(crate) fn parse_cargo(output: &str) -> Option<Counts> {
    static RESULT: OnceLock<Regex> = OnceLock::new();
    let r = re(
        &RESULT,
        r"test result: (?:ok|FAILED)\. (\d+) passed; (\d+) failed;",
    );
    let mut found = false;
    let mut c = Counts::default();
    for cap in r.captures_iter(output) {
        found = true;
        c.passed += num(&cap[1]);
        c.failed += num(&cap[2]);
    }
    found.then_some(c)
}

/// pytest's last summary line: "=== 2 failed, 52 passed in 1.2s ===" or "no tests ran in 0.01s".
pub(crate) fn parse_pytest(output: &str) -> Option<Counts> {
    static IN_TIME: OnceLock<Regex> = OnceLock::new();
    static ITEM: OnceLock<Regex> = OnceLock::new();
    let in_time = re(&IN_TIME, r"\bin \d+(?:\.\d+)?s\b");
    let item = re(&ITEM, r"(\d+) (passed|failed|errors?)\b");
    for line in output.lines().rev() {
        let t = line.trim().trim_matches('=').trim();
        if !in_time.is_match(t)
            || !(t.starts_with(|c: char| c.is_ascii_digit()) || t.starts_with("no tests ran"))
        {
            continue;
        }
        let mut c = Counts::default();
        for cap in item.captures_iter(t) {
            let n = num(&cap[1]);
            match &cap[2] {
                "passed" => c.passed = n,
                "failed" => c.failed = n,
                _ => c.errors = n,
            }
        }
        return Some(c);
    }
    None
}

/// `python -m unittest`: "Ran 5 tests in 0.001s", then "OK" or "FAILED (failures=1, errors=2)".
pub(crate) fn parse_unittest(output: &str) -> Option<Counts> {
    static RAN: OnceLock<Regex> = OnceLock::new();
    static FAILED: OnceLock<Regex> = OnceLock::new();
    static KIND: OnceLock<Regex> = OnceLock::new();
    let ran = re(&RAN, r"(?m)^Ran (\d+) tests? in ");
    let failed_line = re(&FAILED, r"(?m)^FAILED \(([^)]*)\)");
    let kind = re(&KIND, r"(failures|errors)=(\d+)");
    let total = num(&ran.captures_iter(output).last()?[1]);
    let (mut failed, mut errors) = (0, 0);
    if let Some(cap) = failed_line.captures_iter(output).last() {
        for k in kind.captures_iter(&cap[1]) {
            if &k[1] == "failures" {
                failed = num(&k[2]);
            } else {
                errors = num(&k[2]);
            }
        }
    }
    Some(Counts {
        passed: total.saturating_sub(failed + errors),
        failed,
        errors,
    })
}

/// jest ("Tests:  1 failed, 5 passed, 6 total") and vitest ("Tests  1 failed | 5 passed (6)").
fn parse_jest_like(output: &str) -> Option<Counts> {
    static SUMMARY: OnceLock<Regex> = OnceLock::new();
    static ITEM: OnceLock<Regex> = OnceLock::new();
    let summary = re(&SUMMARY, r"(?m)^\s*Tests:?\s+(.+)$");
    let item = re(&ITEM, r"(\d+) (failed|passed)\b");
    let line = summary.captures_iter(output).last()?;
    let mut c = Counts::default();
    for it in item.captures_iter(&line[1]) {
        if &it[2] == "failed" {
            c.failed = num(&it[1]);
        } else {
            c.passed = num(&it[1]);
        }
    }
    Some(c)
}

/// mocha: "5 passing" and "1 failing".
fn parse_mocha(output: &str) -> Option<Counts> {
    static MOCHA: OnceLock<Regex> = OnceLock::new();
    let r = re(&MOCHA, r"(?m)^\s*(\d+) (passing|failing)\b");
    let mut found = false;
    let mut c = Counts::default();
    for cap in r.captures_iter(output) {
        found = true;
        if &cap[2] == "failing" {
            c.failed = num(&cap[1]);
        } else {
            c.passed = num(&cap[1]);
        }
    }
    found.then_some(c)
}

/// `node --test`: "# pass 5" and "# fail 1".
fn parse_node_test(output: &str) -> Option<Counts> {
    static NODE: OnceLock<Regex> = OnceLock::new();
    let r = re(&NODE, r"(?m)^# (pass|fail) (\d+)\s*$");
    let mut found = false;
    let mut c = Counts::default();
    for cap in r.captures_iter(output) {
        found = true;
        if &cap[1] == "fail" {
            c.failed = num(&cap[2]);
        } else {
            c.passed = num(&cap[2]);
        }
    }
    found.then_some(c)
}

/// bun: " 5 pass" and " 1 fail".
fn parse_bun(output: &str) -> Option<Counts> {
    static BUN: OnceLock<Regex> = OnceLock::new();
    let r = re(&BUN, r"(?m)^\s*(\d+) (pass|fail)\s*$");
    let mut found = false;
    let mut c = Counts::default();
    for cap in r.captures_iter(output) {
        found = true;
        if &cap[2] == "fail" {
            c.failed = num(&cap[1]);
        } else {
            c.passed = num(&cap[1]);
        }
    }
    found.then_some(c)
}

/// jest, vitest, mocha, `node --test` and bun, whichever printed a summary.
pub(crate) fn parse_js(output: &str) -> Option<Counts> {
    parse_jest_like(output)
        .or_else(|| parse_mocha(output))
        .or_else(|| parse_node_test(output))
        .or_else(|| parse_bun(output))
}

/// `go test`: packages that passed with at least one test ("ok  pkg"), and tests that failed
/// ("--- FAIL: TestX").
pub(crate) fn parse_go(output: &str) -> (u64, u64) {
    let mut ok_packages = 0;
    let mut failed_tests = 0;
    for line in output.lines() {
        if (line.starts_with("ok ") || line.starts_with("ok\t")) && !line.contains("[no tests") {
            ok_packages += 1;
        } else if line.starts_with("--- FAIL:") {
            failed_tests += 1;
        }
    }
    (ok_packages, failed_tests)
}

fn n_tests(n: u64) -> String {
    if n == 1 {
        "1 test".into()
    } else {
        format!("{n} tests")
    }
}

fn counts_passed(c: Counts) -> String {
    format!("passed ({})", n_tests(c.passed))
}

fn counts_failed(c: Counts) -> String {
    let mut parts = Vec::new();
    if c.failed > 0 {
        parts.push(format!(
            "{} of {} failed",
            c.failed,
            n_tests(c.passed + c.failed)
        ));
    }
    if c.errors > 0 {
        parts.push(format!(
            "{} error{}",
            c.errors,
            if c.errors == 1 { "" } else { "s" }
        ));
    }
    if parts.is_empty() {
        "failed".into()
    } else {
        format!("failed ({})", parts.join(", "))
    }
}

/// Whether the output says a download was needed and could not happen.
pub(crate) fn needs_fetch(output: &str) -> bool {
    static FETCH: OnceLock<Regex> = OnceLock::new();
    re(
        &FETCH,
        r"(?i)attempting to make an HTTP request|offline mode|failed to download|unable to update registry|could not resolve host|temporary failure in name resolution|network is unreachable|nodename nor servname|no such host|dial tcp|module lookup disabled by GOPROXY=off|ENOTFOUND|EAI_AGAIN|Could not transfer artifact|failed to get `[^`]+` as a dependency|no matching package named|failed to fetch|could not connect to",
    )
    .is_match(output)
}

/// Whether the output says the sandbox (not the code) stopped something.
pub(crate) fn sandbox_blocked(output: &str) -> bool {
    static BLOCKED: OnceLock<Regex> = OnceLock::new();
    re(
        &BLOCKED,
        r"(?i)operation not permitted|os error 1\b|\bEPERM\b|Errno 1\]",
    )
    .is_match(output)
}

fn compile_failure(output: &str) -> bool {
    output.contains("could not compile")
        || output.contains("error[E")
        || output.contains("error: aborting due to")
        || output.contains("[build failed]")
}

fn is_test_parser(p: Parser) -> bool {
    matches!(
        p,
        Parser::CargoTest | Parser::Pytest | Parser::Unittest | Parser::Js | Parser::GoTest
    )
}

fn counts_for(parser: Parser, output: &str) -> Option<Counts> {
    match parser {
        Parser::CargoTest => parse_cargo(output),
        Parser::Pytest => parse_pytest(output),
        Parser::Unittest => parse_unittest(output),
        Parser::Js => parse_js(output),
        Parser::Auto => parse_cargo(output)
            .or_else(|| parse_pytest(output))
            .or_else(|| parse_unittest(output))
            .or_else(|| parse_js(output))
            .or_else(|| {
                let (ok, failed) = parse_go(output);
                (ok > 0 || failed > 0).then_some(Counts {
                    passed: ok,
                    failed,
                    errors: 0,
                })
            }),
        Parser::GoTest => {
            let (ok, failed) = parse_go(output);
            (ok > 0 || failed > 0).then_some(Counts {
                // Go prints packages, not tests: one passing package means at least one test.
                passed: ok,
                failed,
                errors: 0,
            })
        }
        _ => None,
    }
}

/// What a run says: how it went, the first line's words, and the tests that passed.
fn status_text(plan: &Plan, end: End, output: &str) -> (CheckOutcome, String, u64) {
    let code = match end {
        End::TimedOut => {
            return (
                CheckOutcome::TimedOut,
                format!("timed out after {} s", plan.timeout.as_secs()),
                0,
            );
        }
        // A cancelled run has no result; callers do not ask for one.
        End::Cancelled => return (CheckOutcome::Failed, "was cancelled".into(), 0),
        End::Exit(code) => code,
    };
    let counts = counts_for(plan.parser, output);
    if code == Some(0) {
        return match plan.kind {
            CheckKind::Fix => (CheckOutcome::Ran, "done".into(), 0),
            CheckKind::Run => (CheckOutcome::Ran, "ran (exit 0)".into(), 0),
            _ if plan.parser == Parser::GofmtCheck => {
                if output.trim().is_empty() {
                    (CheckOutcome::Passed, "passed".into(), 0)
                } else {
                    (
                        CheckOutcome::Failed,
                        "failed (formatting differs)".into(),
                        0,
                    )
                }
            }
            _ if plan.parser == Parser::Auto => match counts {
                Some(c) if c.passed > 0 => (CheckOutcome::Passed, counts_passed(c), c.passed),
                Some(_) => (CheckOutcome::NoTests, "ran, no tests were run".into(), 0),
                None => (
                    CheckOutcome::Ran,
                    "exit 0, no test results recognised".into(),
                    0,
                ),
            },
            _ if is_test_parser(plan.parser) => match counts {
                Some(c) if c.passed > 0 && plan.parser == Parser::GoTest => (
                    CheckOutcome::Passed,
                    // Go reports packages: at least one test ran in each.
                    format!(
                        "passed ({} package{})",
                        c.passed,
                        if c.passed == 1 { "" } else { "s" }
                    ),
                    c.passed,
                ),
                Some(c) if c.passed > 0 => (CheckOutcome::Passed, counts_passed(c), c.passed),
                _ => (CheckOutcome::NoTests, "ran, no tests were run".into(), 0),
            },
            _ => (CheckOutcome::Passed, "passed".into(), 0),
        };
    }
    // Tests that ran and failed come first: that is what the user needs to hear.
    if let Some(c) = counts.filter(|c| c.failed > 0 || c.errors > 0) {
        let text = if plan.parser == Parser::GoTest {
            format!(
                "failed ({} test{} failed)",
                c.failed,
                if c.failed == 1 { "" } else { "s" }
            )
        } else {
            counts_failed(c)
        };
        return (CheckOutcome::Failed, text, c.passed);
    }
    if plan.parser == Parser::Pytest && code == Some(5) {
        return (CheckOutcome::NoTests, "not run (no tests found)".into(), 0);
    }
    if matches!(plan.parser, Parser::Unittest) && output.contains("NO TESTS RAN") {
        return (CheckOutcome::NoTests, "not run (no tests found)".into(), 0);
    }
    if needs_fetch(output) {
        return (
            CheckOutcome::Failed,
            "failed (dependencies need downloading)".into(),
            0,
        );
    }
    if sandbox_blocked(output) {
        return (
            CheckOutcome::Blocked,
            "blocked by the sandbox (not shown to be a code failure)".into(),
            0,
        );
    }
    let exit = |c: Option<i32>| match c {
        Some(c) => format!("exit code {c}"),
        None => "stopped by a signal".to_owned(),
    };
    if plan.kind == CheckKind::Run && !compile_failure(output) {
        let text = match code {
            Some(c) => format!("ran (exit {c})"),
            None => "ran (stopped by a signal)".to_owned(),
        };
        return (CheckOutcome::Failed, text, 0);
    }
    let text = match plan.parser {
        Parser::CargoTest | Parser::CargoBuild | Parser::Clippy if compile_failure(output) => {
            "failed to compile".into()
        }
        Parser::Clippy => "failed (clippy reported problems)".into(),
        Parser::Fmt => "failed (formatting differs)".into(),
        Parser::GoTest | Parser::Plain if compile_failure(output) => "failed to compile".into(),
        Parser::Pytest if output.contains("no tests ran") => "failed (no tests ran)".into(),
        _ => format!("failed ({})", exit(code)),
    };
    (CheckOutcome::Failed, text, 0)
}

/// The part of the output about what failed, for the runners that print one: cargo's `failures:`
/// section and `error[...]` blocks, pytest's FAILURES section, jest's `●` blocks, go's `--- FAIL`
/// lines, unittest's `FAIL:` / `ERROR:` blocks.
pub(crate) fn failure_section(parser: Parser, text: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out: Vec<&str> = Vec::new();
    let mut take = |from: usize, stop: &dyn Fn(&str) -> bool| {
        for l in &lines[from..] {
            if stop(l) {
                break;
            }
            out.push(l);
        }
    };
    match parser {
        Parser::CargoTest | Parser::CargoBuild | Parser::Clippy => {
            if let Some(i) = lines.iter().position(|l| *l == "failures:") {
                take(i, &|l| l.starts_with("test result:"));
            }
            let mut i = 0;
            while i < lines.len() {
                if lines[i].starts_with("error") && lines[i].contains('[')
                    || lines[i].starts_with("error:")
                {
                    let end = lines[i..]
                        .iter()
                        .position(|l| l.trim().is_empty())
                        .map_or(lines.len(), |p| i + p);
                    if !out.is_empty() {
                        out.push("");
                    }
                    out.extend(&lines[i..end.min(i + 25)]);
                    i = end;
                } else {
                    i += 1;
                }
            }
        }
        Parser::Pytest => {
            if let Some(i) = lines.iter().position(|l| {
                l.starts_with('=') && (l.contains(" FAILURES ") || l.contains(" ERRORS "))
            }) {
                take(i, &|l| {
                    l.starts_with('=')
                        && (l.contains("short test summary") || l.contains("warnings summary"))
                });
            }
        }
        Parser::Unittest => {
            for (i, l) in lines.iter().enumerate() {
                if l.starts_with("FAIL: ") || l.starts_with("ERROR: ") {
                    out.push(l);
                    out.extend(
                        lines[i + 1..]
                            .iter()
                            .take_while(|n| !n.starts_with("====="))
                            .take(25),
                    );
                }
            }
        }
        Parser::Js => {
            for (i, l) in lines.iter().enumerate() {
                if l.trim_start().starts_with('\u{25cf}') && !l.contains("Console") {
                    out.push(l);
                    out.extend(
                        lines[i + 1..]
                            .iter()
                            .take_while(|n| !n.trim_start().starts_with('\u{25cf}'))
                            .take(25),
                    );
                }
            }
        }
        Parser::GoTest => {
            for (i, l) in lines.iter().enumerate() {
                if l.starts_with("--- FAIL") {
                    out.push(l);
                    out.extend(
                        lines[i + 1..]
                            .iter()
                            .take_while(|n| n.starts_with(' ') || n.starts_with('\t'))
                            .take(15),
                    );
                }
            }
        }
        _ => {}
    }
    if out.iter().all(|l| l.trim().is_empty()) {
        return None;
    }
    let joined = out.join("\n");
    Some(joined.chars().take(FAILURE_CHARS).collect())
}

/// The output shaped for the model: the last [`OUTPUT_TAIL_CHARS`] characters, and, when the tail
/// cuts them off (and no failure section is shown), up to [`ERROR_HEAD_CHARS`] of the first
/// lines that mention an error.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn shape_output(text: &str) -> String {
    shape_with(text, None)
}

fn shape_with(text: &str, failures: Option<&str>) -> String {
    let text = text.trim_end();
    if text.chars().count() <= OUTPUT_TAIL_CHARS {
        return text.trim_start_matches('\n').to_owned();
    }
    let tail = tail_chars(text, OUTPUT_TAIL_CHARS);
    let cut = &text[..text.len() - tail.len()];
    let mut head = String::new();
    if failures.is_none() {
        for line in cut.lines() {
            let low = line.to_lowercase();
            let hit = (low.contains("error") || low.contains("failed") || low.contains("panicked"))
                && !low.starts_with("test result: ok");
            if !hit {
                continue;
            }
            let line: String = line.trim_end().chars().take(ERROR_LINE_CHARS).collect();
            if head.chars().count() + line.chars().count() + 1 > ERROR_HEAD_CHARS {
                break;
            }
            head.push_str(&line);
            head.push('\n');
        }
    }
    let mut out = String::new();
    if let Some(f) = failures {
        out.push_str(&format!("[failures]\n{f}\n"));
    } else if !head.is_empty() {
        out.push_str(&format!("[first error lines]\n{head}"));
    }
    out.push_str(&format!(
        "[output cut: the last {OUTPUT_TAIL_CHARS} characters]\n{tail}"
    ));
    out
}

/// The result of `run`: the first line by code, notes, then the shaped output.
pub fn build_report(plan: &Plan, run: &RunOutput) -> CheckReport {
    let output = strip_ansi(&run.output);
    let (outcome, status, tests) = status_text(plan, run.end, &output);
    let headline = format!("{}: {status}", plan.label);
    let mut text = headline.clone();
    if outcome.is_problem() || outcome == CheckOutcome::NoTests {
        if needs_fetch(&output) && outcome != CheckOutcome::TimedOut {
            text.push('\n');
            text.push_str(NEEDS_FETCH_NOTE);
        } else if sandbox_blocked(&output) {
            text.push('\n');
            text.push_str(BLOCKED_NOTE);
        }
    }
    let cut = output.trim_end().chars().count() > OUTPUT_TAIL_CHARS;
    let failures = if cut && outcome.is_problem() {
        failure_section(plan.parser, &output)
    } else {
        None
    };
    let shaped = shape_with(&output, failures.as_deref());
    text.push_str("\n[output]\n");
    if shaped.is_empty() {
        text.push_str("(no output)");
    } else {
        text.push_str(&shaped);
    }
    CheckReport {
        headline,
        text,
        outcome,
        kind: plan.kind,
        tests,
        full_log: output,
        cut,
        scoped: plan.scoped,
    }
}
