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

/// The tool-call report (`emily usage --tools`) for the log at `path`: calls per tool and per
/// pack.
pub fn tools_report(path: &Path) -> String {
    let counts = usage::tool_counts(&usage::read_records(path));
    usage::format_tool_report(&counts, &|tool| {
        emily_agent::packs::pack_of_tool(tool).map(str::to_owned)
    })
}

/// Print the report: tokens, or with `--tools` the calls per tool.
pub fn run(ctx: &Ctx, tools: bool) -> Result<()> {
    let path = usage::default_path()?;
    if tools {
        print!("{}", tools_report(&path));
        return Ok(());
    }
    let cfg = ctx.load_config()?;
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
    fn the_tools_report_counts_calls_per_tool_and_pack() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.jsonl");
        assert!(tools_report(&path).starts_with("No tool calls recorded yet"));
        let now = Local::now();
        let call = |tool: &str| UsageRecord {
            ts: now.to_rfc3339(),
            source: "tool".into(),
            model: String::new(),
            input: 0,
            cached: 0,
            output: 0,
            reasoning: 0,
            tool: Some(tool.into()),
        };
        for tool in ["get_time", "stock_quote", "stock_quote", "delete_file"] {
            usage::append(&path, &call(tool), usage::MAX_LOG_BYTES).unwrap();
        }
        let text = tools_report(&path);
        assert!(text.contains("  stock_quote: 2 (finance)"), "{text}");
        assert!(text.contains("  get_time: 1 (core)"), "{text}");
        assert!(text.contains("  delete_file: 1 (files_admin)"), "{text}");
        assert!(
            text.contains("By pack") && text.contains("  finance: 2\n"),
            "{text}"
        );
        // Tool records are not model requests: the token report ignores them.
        assert!(report(&path, None, now).contains("Today: 0 requests"));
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
            tool: None,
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
