//! Calendar, contacts, mail drafts, reminders and notes through the user's Microsoft account
//! (Microsoft Graph): Outlook calendar and contacts, Outlook drafts, Microsoft To Do and
//! OneNote. The Windows counterpart of `mac::productivity`: the same tool names, arguments,
//! confirmations and kinds of answers.
//!
//! The code is plain HTTP and JSON, so it builds and is tested on every system. Only Windows
//! registers it (`win::graph`). Sign-in is [`auth`] (`emily account login`); nothing here can
//! send an email.
//!
//! Times: Graph is asked for UTC (`Prefer: outlook.timezone="UTC"`) and every time is turned
//! into the user's local time here, so daylight saving is handled by the system clock rules and
//! no time zone names are needed.

use std::sync::Arc;

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone, Utc};

use crate::error::AgentError;
use crate::tools::Tool;

pub mod auth;
mod calendar;
pub mod client;
mod contacts;
mod mail;
mod notes;
mod todo;

/// The tools of this group.
pub fn tools() -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(todo::RemindersList),
        Arc::new(todo::Reminders),
        Arc::new(calendar::CalendarEvents),
        Arc::new(calendar::CalendarAdd),
        Arc::new(notes::NotesSearch),
        Arc::new(notes::NotesRead),
        Arc::new(notes::NotesCreate),
        Arc::new(contacts::ContactsFind),
        Arc::new(mail::MailDraft),
    ]
}

/// Parse a date or date-time the model gave. Accepts `2026-11-28T09:00[:00]`, a space instead
/// of the `T`, an RFC 3339 time with an offset (converted to local time), or a bare date
/// (`date_only_hour` o'clock).
pub(super) fn parse_local(text: &str, date_only_hour: u32) -> Result<NaiveDateTime, AgentError> {
    let text = text.trim();
    for fmt in [
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%Y-%m-%dT%H:%M:%S%.f",
    ] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(text, fmt) {
            return Ok(dt);
        }
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(text) {
        return Ok(dt.with_timezone(&Local).naive_local());
    }
    if let Ok(d) = NaiveDate::parse_from_str(text, "%Y-%m-%d")
        && let Some(dt) = d.and_hms_opt(date_only_hour, 0, 0)
    {
        return Ok(dt);
    }
    Err(AgentError::tool(format!(
        "`{text}` is not a date and time; use ISO format like 2026-11-28T09:00"
    )))
}

/// The current local time.
pub(super) fn now_local() -> NaiveDateTime {
    Local::now().naive_local()
}

/// The instant of a local wall-clock time. A time that does not exist (the hour skipped when
/// the clocks go forward) is read as an hour later.
pub(super) fn local_to_utc(local: NaiveDateTime) -> DateTime<Utc> {
    match Local.from_local_datetime(&local) {
        chrono::LocalResult::Single(t) => t.with_timezone(&Utc),
        chrono::LocalResult::Ambiguous(first, _) => first.with_timezone(&Utc),
        chrono::LocalResult::None => Local
            .from_local_datetime(&(local + chrono::Duration::hours(1)))
            .earliest()
            .map_or_else(|| Utc.from_utc_datetime(&local), |t| t.with_timezone(&Utc)),
    }
}

/// A local time as Graph wants it in a request with `"timeZone": "UTC"`.
pub(super) fn to_graph_utc(local: NaiveDateTime) -> String {
    local_to_utc(local).format("%Y-%m-%dT%H:%M:%S").to_string()
}

/// A Graph `dateTime` (UTC, with or without fractional seconds, with or without a `Z`) as a
/// local time.
pub(super) fn utc_to_local(text: &str) -> Option<NaiveDateTime> {
    let text = text.trim().trim_end_matches('Z');
    let naive = NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f").ok()?;
    Some(
        Utc.from_utc_datetime(&naive)
            .with_timezone(&Local)
            .naive_local(),
    )
}

/// "Fri 28 Nov 09:00", for speech-friendly output.
pub(super) fn fmt_when(dt: NaiveDateTime) -> String {
    dt.format("%a %-d %b %H:%M").to_string()
}

/// "Fri 28 Nov".
pub(super) fn fmt_day(dt: NaiveDateTime) -> String {
    dt.format("%a %-d %b").to_string()
}

/// Collapse whitespace and cut to `max` characters, adding an ellipsis.
pub(super) fn clip(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(max) {
        None => flat,
        Some((i, _)) => format!("{}…", flat[..i].trim_end()),
    }
}

/// A string field of a JSON object, empty when missing or null.
pub(super) fn text_of<'a>(v: &'a serde_json::Value, key: &str) -> &'a str {
    v.get(key).and_then(serde_json::Value::as_str).unwrap_or("")
}

/// Escape text for an HTML page.
pub(super) fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_date_shapes_models_produce() {
        let want = NaiveDate::from_ymd_opt(2026, 11, 28)
            .unwrap()
            .and_hms_opt(9, 30, 0)
            .unwrap();
        for s in [
            "2026-11-28T09:30",
            "2026-11-28T09:30:00",
            "2026-11-28 09:30",
            " 2026-11-28T09:30:00.000 ",
        ] {
            assert_eq!(parse_local(s, 9).unwrap(), want, "{s}");
        }
        assert_eq!(
            parse_local("2026-11-28", 8).unwrap(),
            NaiveDate::from_ymd_opt(2026, 11, 28)
                .unwrap()
                .and_hms_opt(8, 0, 0)
                .unwrap()
        );
        for bad in ["tomorrow", "", "2026-13-40", "09:00"] {
            assert!(parse_local(bad, 9).is_err(), "{bad}");
        }
    }

    #[test]
    fn local_and_utc_times_round_trip() {
        // Midday in the middle of the month: never inside a daylight-saving change.
        let local = parse_local("2026-07-15T12:30", 9).unwrap();
        let utc = to_graph_utc(local);
        assert_eq!(utc_to_local(&utc), Some(local));
        assert_eq!(
            utc_to_local("2026-11-28T09:00:00.0000000"),
            utc_to_local("2026-11-28T09:00:00Z")
        );
        assert_eq!(utc_to_local("not a time"), None);
    }

    #[test]
    fn formats_for_speech() {
        let dt = parse_local("2026-11-28T09:05", 9).unwrap();
        assert_eq!(fmt_when(dt), "Sat 28 Nov 09:05");
        assert_eq!(fmt_day(dt), "Sat 28 Nov");
        assert_eq!(clip("a  b\n c", 10), "a b c");
        assert_eq!(clip("héllo wörld", 5), "héllo…");
        assert_eq!(escape_html("<a & \"b\">"), "&lt;a &amp; &quot;b&quot;&gt;");
    }

    #[test]
    fn the_group_has_unique_valid_tools_with_the_right_flags() {
        let tools = tools();
        let mut names = Vec::new();
        for t in &tools {
            let spec = t.spec();
            assert!(crate::tools::is_valid_tool_name(&spec.name));
            assert!(spec.description.len() > 20, "{}", spec.name);
            assert_eq!(spec.input_schema["type"], "object");
            names.push(spec.name);
        }
        let mut sorted = names.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), names.len(), "duplicate names");
        // The same names as the Mac tools (without messages).
        for want in [
            "reminders_list",
            "reminders",
            "calendar_events",
            "calendar_add",
            "notes_search",
            "notes_read",
            "notes_create",
            "contacts_find",
            "mail_draft",
        ] {
            assert!(names.iter().any(|n| n == want), "{want}");
        }
        let flags = |name: &str| {
            let t = tools.iter().find(|t| t.spec().name == name).unwrap();
            (t.untrusted(), t.sensitive())
        };
        assert_eq!(flags("calendar_events"), (true, false));
        assert_eq!(flags("calendar_add"), (false, true));
        assert_eq!(flags("notes_search"), (true, false));
        assert_eq!(flags("notes_read"), (true, false));
        assert_eq!(flags("notes_create"), (false, true));
        assert_eq!(flags("contacts_find"), (false, false));
        assert_eq!(flags("mail_draft"), (false, true));
        assert_eq!(flags("reminders_list"), (true, false));
        assert_eq!(flags("reminders"), (false, true));
    }
}
