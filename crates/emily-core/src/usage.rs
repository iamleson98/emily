//! Token usage log: one JSON line per model request in `<data_dir>/usage.jsonl`, and the
//! aggregation behind `emily usage`.
//!
//! Logging is best effort and cheap (an append, no fsync): a failure is only a debug log line,
//! never an error for the request that was being counted. Nothing is written until
//! [`init_default`] (or [`init`]) names the file, so tests and one-shot tools stay silent.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, Duration, Local};
use serde::{Deserialize, Serialize};

use crate::config::UsageConfig;
use crate::paths;

/// File name inside the data directory.
pub const FILE_NAME: &str = "usage.jsonl";
/// The log is trimmed (oldest half dropped) once it grows beyond this many bytes.
pub const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

/// One counted request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRecord {
    /// When the request finished (RFC 3339).
    pub ts: String,
    /// Where it came from: `conversation`, `deep_work`, `memory`, `ask_expert`, ...
    pub source: String,
    /// Model id.
    pub model: String,
    /// Prompt tokens, including the cached ones.
    pub input: u64,
    /// Prompt tokens served from the provider's cache.
    pub cached: u64,
    /// Completion tokens, including reasoning.
    pub output: u64,
    /// Of `output`, the reasoning tokens.
    pub reasoning: u64,
}

static SINK: OnceLock<PathBuf> = OnceLock::new();
static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// Start logging to `<data_dir>/usage.jsonl`. Later calls are ignored.
pub fn init_default() {
    match paths::data_dir() {
        Ok(dir) => init(dir.join(FILE_NAME)),
        Err(e) => tracing::debug!("usage log disabled: {e}"),
    }
}

/// Start logging to `path`. Later calls are ignored.
pub fn init(path: PathBuf) {
    let _ = SINK.set(path);
}

/// Where `emily usage` reads from.
pub fn default_path() -> Result<PathBuf, crate::CoreError> {
    Ok(paths::data_dir()?.join(FILE_NAME))
}

/// Count one request. Does nothing before [`init`]; never fails.
pub fn record(source: &str, model: &str, input: u32, cached: u32, output: u32, reasoning: u32) {
    let Some(path) = SINK.get() else { return };
    if input == 0 && output == 0 {
        return;
    }
    let rec = UsageRecord {
        ts: Local::now().to_rfc3339(),
        source: source.to_owned(),
        model: model.to_owned(),
        input: input.into(),
        cached: cached.into(),
        output: output.into(),
        reasoning: reasoning.into(),
    };
    if let Err(e) = append(path, &rec, MAX_LOG_BYTES) {
        tracing::debug!("could not write the usage log: {e}");
    }
}

/// Append `rec` to `path`, first trimming the file when it is over `max_bytes`.
///
/// The menu-bar app and `emily chat`/`ask` are separate processes appending to the same file, so
/// append and trim run under an advisory lock on a sidecar `usage.jsonl.lock` (the data file
/// itself is renamed by a trim, so locking it would lock a stale inode). The line goes out in one
/// `write_all` on an `O_APPEND` handle.
pub fn append(path: &Path, rec: &UsageRecord, max_bytes: u64) -> std::io::Result<()> {
    let mut line = serde_json::to_string(rec).map_err(std::io::Error::other)?;
    line.push('\n');
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Best effort: if the lock cannot be had, still append (a single O_APPEND write is atomic
    // enough); only the trim is skipped.
    // Opened for writing, not append-only: on Windows, locking needs read or write access, and
    // an append-only handle has neither, so the lock (and so the trim) would never happen.
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("jsonl.lock"))
        .ok();
    let locked = lock.as_ref().is_some_and(|f| f.lock().is_ok());
    if locked && std::fs::metadata(path).is_ok_and(|m| m.len() > max_bytes) {
        trim(path)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    let res = file.write_all(line.as_bytes());
    if locked && let Some(f) = &lock {
        let _ = f.unlock();
    }
    res
}

/// Drop the oldest half of the lines. The caller holds the file lock.
fn trim(path: &Path) -> std::io::Result<()> {
    let text = std::fs::read_to_string(path)?;
    let lines: Vec<&str> = text.lines().collect();
    let kept = &lines[lines.len() / 2..];
    let tmp = path.with_extension(format!("jsonl.{}.tmp", std::process::id()));
    std::fs::write(&tmp, format!("{}\n", kept.join("\n")))?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Read every parsable record; a missing file is an empty log and bad lines are skipped.
pub fn read_records(path: &Path) -> Vec<UsageRecord> {
    std::fs::read_to_string(path)
        .map(|text| {
            text.lines()
                .filter_map(|l| serde_json::from_str(l).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Summed counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Totals {
    /// Requests.
    pub requests: u64,
    /// Prompt tokens (cached included).
    pub input: u64,
    /// Cached prompt tokens.
    pub cached: u64,
    /// Completion tokens (reasoning included).
    pub output: u64,
    /// Reasoning tokens.
    pub reasoning: u64,
}

impl Totals {
    fn add(&mut self, r: &UsageRecord) {
        self.requests += 1;
        self.input += r.input;
        self.cached += r.cached;
        self.output += r.output;
        self.reasoning += r.reasoning;
    }
}

/// Totals for one period, overall and per source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    /// "Today", "Last 7 days", ...
    pub label: &'static str,
    /// Everything in the period.
    pub total: Totals,
    /// Per source, sorted by name.
    pub by_source: BTreeMap<String, Totals>,
}

/// Totals for today (since local midnight), the last 7 days and the last 30 days.
pub fn summarize(records: &[UsageRecord], now: DateTime<Local>) -> Vec<Window> {
    let midnight = now
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .and_then(|t| t.and_local_timezone(Local).earliest())
        .unwrap_or(now - Duration::hours(24));
    let spans = [
        ("Today", midnight),
        ("Last 7 days", now - Duration::days(7)),
        ("Last 30 days", now - Duration::days(30)),
    ];
    let parsed: Vec<(DateTime<Local>, &UsageRecord)> = records
        .iter()
        .filter_map(|r| {
            let t = DateTime::parse_from_rfc3339(&r.ts).ok()?;
            Some((t.with_timezone(&Local), r))
        })
        .collect();
    spans
        .into_iter()
        .map(|(label, since)| {
            let mut w = Window {
                label,
                total: Totals::default(),
                by_source: BTreeMap::new(),
            };
            for (_, r) in parsed.iter().filter(|(t, _)| *t >= since && *t <= now) {
                w.total.add(r);
                w.by_source.entry(r.source.clone()).or_default().add(r);
            }
            w
        })
        .collect()
}

/// Prices per million tokens, in whatever currency the user chose.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Prices {
    /// Uncached input.
    pub input: f64,
    /// Cached input.
    pub cached: f64,
    /// Output (reasoning included).
    pub output: f64,
}

impl Prices {
    /// The configured prices; `None` unless at least the input and output prices are set.
    pub fn from_config(cfg: &UsageConfig) -> Option<Self> {
        let input = cfg.price_input_per_million?;
        Some(Self {
            input,
            cached: cfg.price_cached_per_million.unwrap_or(input),
            output: cfg.price_output_per_million?,
        })
    }

    /// Estimated cost of `t`.
    pub fn cost(&self, t: &Totals) -> f64 {
        let uncached = t.input.saturating_sub(t.cached) as f64;
        (uncached * self.input + t.cached as f64 * self.cached + t.output as f64 * self.output)
            / 1_000_000.0
    }
}

/// `1234567` -> `"1,234,567"`.
fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn line(label: &str, t: &Totals, prices: Option<&Prices>) -> String {
    let pct = if t.input > 0 {
        t.cached as f64 * 100.0 / t.input as f64
    } else {
        0.0
    };
    let mut s = format!(
        "{label}: {} requests, input {} tokens ({pct:.0}% cached), output {} tokens (of which reasoning {})",
        grouped(t.requests),
        grouped(t.input),
        grouped(t.output),
        grouped(t.reasoning),
    );
    if let Some(p) = prices {
        s.push_str(&format!(", cost about {:.4}", p.cost(t)));
    }
    s
}

/// The text `emily usage` prints.
pub fn format_report(windows: &[Window], prices: Option<&Prices>) -> String {
    let mut out = String::new();
    for w in windows {
        out.push_str(&line(w.label, &w.total, prices));
        out.push('\n');
        for (source, t) in &w.by_source {
            out.push_str(&line(&format!("  {source}"), t, prices));
            out.push('\n');
        }
        out.push('\n');
    }
    if prices.is_none() {
        out.push_str(
            "No prices set. To see estimated cost, add to the config file: [usage] \
             price_input_per_million, price_cached_per_million, price_output_per_million.\n",
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(ts: DateTime<Local>, source: &str, input: u64, cached: u64, output: u64) -> UsageRecord {
        UsageRecord {
            ts: ts.to_rfc3339(),
            source: source.into(),
            model: "m".into(),
            input,
            cached,
            output,
            reasoning: output / 2,
        }
    }

    #[test]
    fn records_append_as_json_lines_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join(FILE_NAME);
        let a = rec(Local::now(), "conversation", 100, 40, 10);
        let b = rec(Local::now(), "deep_work", 200, 0, 20);
        append(&path, &a, MAX_LOG_BYTES).unwrap();
        append(&path, &b, MAX_LOG_BYTES).unwrap();
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        f.write_all(b"garbage\n").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.lines()
                .next()
                .unwrap()
                .contains("\"source\":\"conversation\"")
        );
        assert_eq!(read_records(&path), vec![a, b]);
        assert!(read_records(&dir.path().join("none")).is_empty());
    }

    #[test]
    fn an_oversized_log_loses_its_oldest_half() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        for i in 0..10 {
            append(
                &path,
                &rec(Local::now(), &format!("s{i}"), 1, 0, 1),
                1 << 20,
            )
            .unwrap();
        }
        let size = std::fs::metadata(&path).unwrap().len();
        // The next append sees a file over the limit and trims first.
        append(&path, &rec(Local::now(), "new", 1, 0, 1), size - 1).unwrap();
        let sources: Vec<_> = read_records(&path).into_iter().map(|r| r.source).collect();
        assert_eq!(sources, ["s5", "s6", "s7", "s8", "s9", "new"]);
    }

    #[test]
    fn windows_sum_per_source() {
        let now = Local::now();
        let records = vec![
            rec(now - Duration::seconds(1), "conversation", 100, 50, 10),
            rec(now - Duration::seconds(2), "conversation", 100, 100, 10),
            rec(now - Duration::days(3), "deep_work", 1000, 500, 100),
            rec(now - Duration::days(20), "memory", 10, 0, 1),
            rec(now - Duration::days(40), "memory", 99, 0, 99),
        ];
        let w = summarize(&records, now);
        assert_eq!(w.len(), 3);
        assert_eq!(w[1].label, "Last 7 days");
        assert_eq!(w[1].total.requests, 3);
        assert_eq!(w[1].by_source["deep_work"].input, 1000);
        assert_eq!(w[2].total.requests, 4);
        assert_eq!(w[2].total.input, 1210);
        assert_eq!(w[2].total.cached, 650);
        assert!(w[0].total.requests <= 2);
    }

    #[test]
    fn concurrent_appends_with_trims_lose_no_lines_and_leave_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let handles: Vec<_> = (0..4u64)
            .map(|t| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for i in 0..60u64 {
                        let r = rec(Local::now(), "conversation", t * 1000 + i, 0, 1);
                        // A tiny cap forces frequent trims.
                        append(&path, &r, 2_000).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let parsed = read_records(&path);
        assert_eq!(
            parsed.len(),
            text.lines().count(),
            "every line is whole JSON"
        );
        // A later append lands after the trims and survives.
        append(
            &path,
            &rec(Local::now(), "conversation", 9_999, 0, 1),
            2_000,
        )
        .unwrap();
        assert!(read_records(&path).iter().any(|r| r.input == 9_999));
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn a_trim_uses_a_per_process_temp_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        for i in 0..20 {
            append(&path, &rec(Local::now(), "a", i, 0, 1), MAX_LOG_BYTES).unwrap();
        }
        trim(&path).unwrap();
        assert_eq!(read_records(&path).len(), 10);
        let tmp = path.with_extension(format!("jsonl.{}.tmp", std::process::id()));
        assert!(!tmp.exists(), "the temp file was renamed away");
    }

    #[test]
    fn prices_need_input_and_output_and_cached_defaults_to_input() {
        let mut cfg = UsageConfig::default();
        assert_eq!(Prices::from_config(&cfg), None);
        cfg.price_input_per_million = Some(1.0);
        assert_eq!(Prices::from_config(&cfg), None);
        cfg.price_output_per_million = Some(4.0);
        let p = Prices::from_config(&cfg).unwrap();
        assert_eq!(p.cached, 1.0);
        cfg.price_cached_per_million = Some(0.1);
        let p = Prices::from_config(&cfg).unwrap();
        let t = Totals {
            requests: 1,
            input: 2_000_000,
            cached: 1_000_000,
            output: 500_000,
            reasoning: 0,
        };
        assert!((p.cost(&t) - (1.0 + 0.1 + 2.0)).abs() < 1e-9);
    }

    #[test]
    fn report_shows_percent_cached_sources_and_the_price_hint() {
        let now = Local::now();
        let records = vec![
            rec(now, "conversation", 1_234_567, 1_000_000, 2_000),
            rec(now, "deep_work", 100, 0, 10),
        ];
        let w = summarize(&records, now);
        let text = format_report(&w, None);
        assert!(text.contains("Last 7 days: 2 requests, input 1,234,667 tokens (81% cached)"));
        assert!(text.contains("  conversation: 1 requests"));
        assert!(text.contains("(of which reasoning 1,000)"));
        assert!(text.contains("No prices set"));
        let p = Prices {
            input: 1.0,
            cached: 0.1,
            output: 2.0,
        };
        let priced = format_report(&w, Some(&p));
        assert!(priced.contains("cost about") && !priced.contains("No prices set"));
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(1000), "1,000");
    }
}
