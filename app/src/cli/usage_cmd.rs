//! `emily usage`: token totals from the usage log, with optional cost estimates.

use std::path::Path;

use anyhow::Result;
use chrono::{DateTime, Local};
use emily_core::usage::{self, Prices};

use super::Ctx;

/// The report text for the log at `path`.
pub fn report(path: &Path, prices: Option<&Prices>, now: DateTime<Local>) -> String {
    let records = usage::read_records(path);
    if records.is_empty() {
        return format!(
            "No usage recorded yet ({}). It fills as Emily talks to the model.\n",
            path.display()
        );
    }
    usage::format_report(&usage::summarize(&records, now), prices)
}

/// Print the report.
pub fn run(ctx: &Ctx) -> Result<()> {
    let cfg = ctx.load_config()?;
    let path = usage::default_path()?;
    let prices = Prices::from_config(&cfg.usage);
    print!("{}", report(&path, prices.as_ref(), Local::now()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use emily_core::usage::UsageRecord;

    #[test]
    fn an_empty_log_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let text = report(&dir.path().join("usage.jsonl"), None, Local::now());
        assert!(text.starts_with("No usage recorded yet"));
    }

    #[test]
    fn a_log_prints_windows_sources_and_the_price_hint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.jsonl");
        let now = Local::now();
        let rec = UsageRecord {
            ts: now.to_rfc3339(),
            source: "deep_work".into(),
            model: "m".into(),
            input: 1000,
            cached: 750,
            output: 50,
            reasoning: 20,
        };
        usage::append(&path, &rec, usage::MAX_LOG_BYTES).unwrap();
        let text = report(&path, None, now);
        assert!(text.contains("Last 7 days: 1 requests, input 1,000 tokens (75% cached)"));
        assert!(text.contains("Last 30 days") && text.contains("  deep_work:"));
        assert!(text.contains("No prices set"));
        let p = Prices {
            input: 1.0,
            cached: 0.1,
            output: 2.0,
        };
        assert!(report(&path, Some(&p), now).contains("cost about"));
    }
}
