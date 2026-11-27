//! `get_time`: the current local date, time and timezone.

use async_trait::async_trait;
use chrono::{DateTime, Local, TimeZone};
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::{Tool, ToolContext};
use crate::error::AgentError;

/// Reports the user's current local date and time.
pub struct GetTime;

/// The IANA name of the system timezone (e.g. `Asia/Ho_Chi_Minh`) if it can be determined,
/// else a `UTC+07:00` style label.
pub(crate) fn timezone_label(now: &DateTime<Local>) -> String {
    iana_timezone().unwrap_or_else(|| format!("UTC{}", now.format("%:z")))
}

fn iana_timezone() -> Option<String> {
    if let Ok(tz) = std::env::var("TZ") {
        let tz = tz.trim().trim_start_matches(':');
        if !tz.is_empty() && !tz.starts_with('/') {
            return Some(tz.to_owned());
        }
    }
    let link = std::fs::read_link("/etc/localtime").ok()?;
    let link = link.to_string_lossy();
    link.split_once("zoneinfo/")
        .map(|(_, name)| name.to_owned())
}

/// Format a time as the tool's human-readable answer.
pub(crate) fn describe_time<Tz: TimeZone>(now: &DateTime<Tz>, tz_name: &str) -> String
where
    Tz::Offset: std::fmt::Display,
{
    format!(
        "{} {}, {} (timezone {}, UTC{})",
        now.format("%A"),
        now.format("%-d %B %Y"),
        now.format("%H:%M:%S"),
        tz_name,
        now.format("%:z"),
    )
}

#[async_trait]
impl Tool for GetTime {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "get_time".into(),
            description: "Get the current local date, time and timezone. Use it whenever the \
                          exact time or date matters, or to work out relative dates."
                .into(),
            input_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
        }
    }

    async fn call(&self, _input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        let now = Local::now();
        Ok(describe_time(&now, &timezone_label(&now)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    #[test]
    fn formats_date_time_and_zone() {
        let tz = FixedOffset::east_opt(7 * 3600).unwrap();
        let t = tz.with_ymd_and_hms(2026, 11, 26, 14, 5, 9).unwrap();
        assert_eq!(
            describe_time(&t, "Asia/Ho_Chi_Minh"),
            "Thursday 26 November 2026, 14:05:09 (timezone Asia/Ho_Chi_Minh, UTC+07:00)"
        );
    }
}
