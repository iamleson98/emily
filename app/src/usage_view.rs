//! Token use for the menu and the Settings window, read from the usage log.
//!
//! The log is capped at about 5 MB and always read on a helper thread, so the whole file is
//! read (a busy week could be older than any "last part" of it). The sums are plain functions
//! of the records, so they are tested without a file.

use std::collections::BTreeMap;
use std::path::Path;

use chrono::{DateTime, Duration, Local};
use emily_core::usage::UsageRecord;

/// Summed tokens.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tally {
    /// Requests to the model.
    pub requests: u64,
    /// Tokens sent (cached ones included).
    pub input: u64,
    /// Tokens received.
    pub output: u64,
}

impl Tally {
    fn add(&mut self, r: &UsageRecord) {
        self.requests += 1;
        self.input += r.input;
        self.output += r.output;
    }

    /// Everything that went over the wire.
    pub fn total(&self) -> u64 {
        self.input + self.output
    }
}

/// What the menu and the Usage page show.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageSummary {
    /// Since midnight.
    pub today: Tally,
    /// The last seven days.
    pub week: Tally,
    /// The last seven days per model, biggest first.
    pub models: Vec<(String, Tally)>,
}

/// Sum `records` for today and the last week.
pub fn summarize(records: &[UsageRecord], now: DateTime<Local>) -> UsageSummary {
    let midnight = now
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .and_then(|t| t.and_local_timezone(Local).earliest())
        .unwrap_or(now - Duration::hours(24));
    let week_start = now - Duration::days(7);
    let mut out = UsageSummary::default();
    let mut models: BTreeMap<String, Tally> = BTreeMap::new();
    // Tool-call records carry no tokens: they are not model requests.
    for r in records.iter().filter(|r| r.tool.is_none()) {
        let Ok(t) = DateTime::parse_from_rfc3339(&r.ts) else {
            continue;
        };
        let t = t.with_timezone(&Local);
        if t < week_start || t > now {
            continue;
        }
        out.week.add(r);
        models.entry(r.model.clone()).or_default().add(r);
        if t >= midnight {
            out.today.add(r);
        }
    }
    let mut models: Vec<_> = models.into_iter().collect();
    models.sort_by_key(|(_, t)| std::cmp::Reverse(t.total()));
    out.models = models;
    out
}

/// Read the whole log and sum it. Call it off the main thread.
pub fn load(path: &Path, now: DateTime<Local>) -> UsageSummary {
    summarize(&emily_core::usage::read_records(path), now)
}

/// `12_345` becomes "12.3k", `2_500_000` becomes "2.5M".
pub fn compact(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=999_999 => format!("{:.1}k", n as f64 / 1_000.0),
        _ => format!("{:.1}M", n as f64 / 1_000_000.0),
    }
}

/// The menu line.
pub fn menu_line(today: &Tally) -> String {
    format!("Today: {} tokens", compact(today.total()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use emily_core::usage;

    fn rec(ts: DateTime<Local>, model: &str, input: u64, output: u64) -> UsageRecord {
        UsageRecord {
            ts: ts.to_rfc3339(),
            source: "conversation".into(),
            model: model.into(),
            input,
            cached: 0,
            output,
            reasoning: 0,
            tool: None,
        }
    }

    #[test]
    fn numbers_are_short() {
        assert_eq!(compact(0), "0");
        assert_eq!(compact(999), "999");
        assert_eq!(compact(12_345), "12.3k");
        assert_eq!(compact(2_500_000), "2.5M");
    }

    #[test]
    fn days_and_models_add_up() {
        let now = Local::now();
        let records = [
            rec(now - Duration::minutes(1), "big", 1000, 100),
            rec(now - Duration::minutes(2), "small", 50, 10),
            rec(now - Duration::days(3), "big", 500, 50),
            rec(now - Duration::days(30), "big", 9999, 9999),
        ];
        let s = summarize(&records, now);
        assert_eq!(s.week.requests, 3);
        assert_eq!(s.week.total(), 1710);
        assert!(s.today.requests >= 2 && s.today.total() >= 1160);
        assert_eq!(s.models[0].0, "big");
        assert_eq!(s.models[0].1.total(), 1650);
        assert_eq!(s.models[1].0, "small");
    }

    #[test]
    fn a_missing_file_is_empty_and_a_log_is_summed() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("usage.jsonl");
        assert_eq!(load(&path, Local::now()), UsageSummary::default());
        let now = Local::now();
        usage::append(&path, &rec(now, "m", 10, 5), usage::MAX_LOG_BYTES).expect("write");
        let s = load(&path, now + Duration::seconds(1));
        assert_eq!(s.today.total(), 15);
        assert_eq!(menu_line(&s.today), "Today: 15 tokens");
    }
}
