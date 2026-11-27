//! Reminders, Calendar, Notes, Contacts, Mail drafts and Messages.
//!
//! Every script is a constant (JavaScript for Automation where possible, so dates arrive as
//! ISO-8601 local times and `new Date(iso)` parses them without locale surprises). Values from
//! the model or the user are passed only as `argv`, never pasted into script text.

use std::sync::Arc;

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime};
use serde::de::DeserializeOwned;

use crate::error::AgentError;
use crate::tools::Tool;

mod calendar;
mod contacts;
mod mail;
mod messages;
mod messages_read;
mod notes;
mod reminders;

/// The tools of this group.
pub fn tools() -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(reminders::RemindersList),
        Arc::new(reminders::Reminders),
        Arc::new(calendar::CalendarEvents),
        Arc::new(calendar::CalendarAdd),
        Arc::new(notes::NotesSearch),
        Arc::new(notes::NotesRead),
        Arc::new(notes::NotesCreate),
        Arc::new(contacts::ContactsFind),
        Arc::new(mail::MailDraft),
        Arc::new(messages::SendMessage::new()),
        Arc::new(messages_read::MessagesRead::new()),
    ]
}

/// JavaScript prepended to every JXA script: local ISO formatting of dates.
const JS_HELPERS: &str = "\
function pad(n) { return (n < 10 ? '0' : '') + n; }
function iso(d) {
  if (!d) return null;
  return d.getFullYear() + '-' + pad(d.getMonth() + 1) + '-' + pad(d.getDate()) + 'T' +
    pad(d.getHours()) + ':' + pad(d.getMinutes()) + ':' + pad(d.getSeconds());
}
";

/// A full JXA script: the shared helpers followed by `body` (which defines `run(argv)`).
pub(super) fn script(body: &str) -> String {
    format!("{JS_HELPERS}{body}")
}

/// Format of the local ISO times passed to the scripts.
const ISO_FORMAT: &str = "%Y-%m-%dT%H:%M:%S";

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

/// A time in the form the scripts expect.
pub(super) fn to_iso(dt: NaiveDateTime) -> String {
    dt.format(ISO_FORMAT).to_string()
}

/// The current local time.
pub(super) fn now_local() -> NaiveDateTime {
    Local::now().naive_local()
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

/// Parse the JSON a script printed.
pub(super) fn parse_json<T: DeserializeOwned>(out: &str) -> Result<T, AgentError> {
    serde_json::from_str(out).map_err(|e| {
        AgentError::tool(format!(
            "unexpected answer from the app ({e}): {}",
            clip(out, 200)
        ))
    })
}

/// Compile `source` (never run it) with `osacompile` and assert that it is valid.
#[cfg(test)]
pub(super) fn assert_compiles(lang: super::osa::Lang, source: &str) {
    use super::osa::Lang;
    let dir = crate::testutil::TempDir::new("osacompile");
    let src = dir.path().join("script.txt");
    std::fs::write(&src, source).unwrap();
    let out = dir.path().join("script.scpt");
    let lang = match lang {
        Lang::AppleScript => "AppleScript",
        Lang::JavaScript => "JavaScript",
    };
    let result = std::process::Command::new("osacompile")
        .args(["-l", lang, "-o"])
        .arg(&out)
        .arg(&src)
        .output();
    match result {
        Ok(o) => assert!(
            o.status.success(),
            "osacompile failed: {}\n--- script ---\n{source}",
            String::from_utf8_lossy(&o.stderr)
        ),
        // Not on a Mac: nothing to check against.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => panic!("could not run osacompile: {e}"),
    }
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
        // With an offset the instant is kept and shown in local time.
        let with_offset = parse_local("2026-11-28T09:30:00+00:00", 9).unwrap();
        let utc = DateTime::parse_from_rfc3339("2026-11-28T09:30:00+00:00").unwrap();
        assert_eq!(with_offset, utc.with_timezone(&Local).naive_local());
        for bad in ["tomorrow", "", "2026-13-40", "09:00"] {
            assert!(parse_local(bad, 9).is_err(), "{bad}");
        }
    }

    #[test]
    fn iso_round_trips_and_formats_for_speech() {
        let dt = parse_local("2026-11-28T09:05", 9).unwrap();
        assert_eq!(to_iso(dt), "2026-11-28T09:05:00");
        assert_eq!(fmt_when(dt), "Sat 28 Nov 09:05");
        assert_eq!(fmt_day(dt), "Sat 28 Nov");
    }

    #[test]
    fn clip_flattens_and_truncates() {
        assert_eq!(clip("a  b\n c", 10), "a b c");
        assert_eq!(clip("héllo wörld", 5), "héllo…");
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
        assert_eq!(flags("send_message"), (false, true));
        assert_eq!(flags("messages_read"), (true, false));
        assert_eq!(flags("reminders"), (false, true));
    }
}
