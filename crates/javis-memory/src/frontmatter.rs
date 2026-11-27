//! Hand-written reader and writer for the simple `---` / `key: value` / `---` header format.
//!
//! This is deliberately not YAML: one `key: value` pair per line, values are plain strings
//! split at the first colon, blank lines and `#` comments are ignored.

use chrono::{DateTime, SecondsFormat, Utc};

use crate::model::{Lifecycle, Memory, MemoryKind};

/// Why a document could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FrontmatterError {
    /// The first line was not `---`.
    #[error("missing opening `---`")]
    MissingOpening,
    /// No closing `---` line was found.
    #[error("missing closing `---`")]
    MissingClosing,
    /// A header line had no `key: value` shape.
    #[error("malformed header line `{0}`")]
    BadLine(String),
    /// A required field was absent or empty.
    #[error("missing required field `{0}`")]
    MissingField(&'static str),
    /// A timestamp field could not be parsed.
    #[error("invalid timestamp in `{0}`")]
    BadTimestamp(&'static str),
}

/// A parsed document: header pairs in file order plus the remaining body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parsed<'a> {
    /// Header `(key, value)` pairs.
    pub fields: Vec<(String, String)>,
    /// Everything after the closing `---` line (untrimmed).
    pub body: &'a str,
}

impl Parsed<'_> {
    /// Look up a header value by key.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

/// Split a document into header fields and body.
pub fn parse(text: &str) -> Result<Parsed<'_>, FrontmatterError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.split_inclusive('\n');
    match lines.next() {
        Some(first) if first.trim_end() == "---" => {}
        _ => return Err(FrontmatterError::MissingOpening),
    }
    let mut consumed = text.split_inclusive('\n').next().map_or(0, str::len);
    let mut fields = Vec::new();
    for line in lines {
        consumed += line.len();
        let trimmed = line.trim_end();
        if trimmed == "---" {
            return Ok(Parsed {
                fields,
                body: &text[consumed..],
            });
        }
        if trimmed.trim().is_empty() || trimmed.trim_start().starts_with('#') {
            continue;
        }
        let (key, value) = trimmed
            .split_once(':')
            .ok_or_else(|| FrontmatterError::BadLine(trimmed.to_string()))?;
        let key = key.trim();
        if key.is_empty() {
            return Err(FrontmatterError::BadLine(trimmed.to_string()));
        }
        fields.push((key.to_string(), value.trim().to_string()));
    }
    Err(FrontmatterError::MissingClosing)
}

/// Render a document. Newlines inside header values are flattened to spaces.
pub fn write(fields: &[(&str, &str)], body: &str) -> String {
    let mut out = String::from("---\n");
    for (k, v) in fields {
        let flat: String = v
            .chars()
            .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
            .collect();
        out.push_str(k);
        out.push_str(": ");
        out.push_str(flat.trim());
        out.push('\n');
    }
    out.push_str("---\n");
    out.push_str(body.trim());
    out.push('\n');
    out
}

fn fmt_time(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Serialize a memory to its on-disk markdown form.
pub fn memory_to_markdown(m: &Memory) -> String {
    let pinned = if m.pinned { "true" } else { "false" };
    let created = fmt_time(m.created);
    let updated = fmt_time(m.updated);
    let opt_time = |t: Option<DateTime<Utc>>| t.map(fmt_time);
    let valid_until = opt_time(m.life.valid_until);
    let retired = opt_time(m.life.retired);
    let last_used = opt_time(m.life.last_used);
    let use_count = (m.life.use_count > 0).then(|| m.life.use_count.to_string());
    let mut fields: Vec<(&str, &str)> = vec![
        ("title", &m.title),
        ("kind", m.kind.as_str()),
        ("pinned", pinned),
        ("created", &created),
        ("updated", &updated),
    ];
    let optional = [
        ("valid_until", valid_until.as_deref()),
        ("superseded_by", m.life.superseded_by.as_deref()),
        ("retired", retired.as_deref()),
        ("last_used", last_used.as_deref()),
        ("use_count", use_count.as_deref()),
    ];
    fields.extend(optional.into_iter().filter_map(|(k, v)| v.map(|v| (k, v))));
    write(&fields, &m.content)
}

/// Parse a memory file. `id` is the file stem. Missing `kind`/`pinned`/timestamps fall back to
/// defaults (`fact`, `false`, `fallback_time`) so hand-written files still load; a missing
/// title or empty body is an error.
pub fn memory_from_markdown(
    id: &str,
    text: &str,
    fallback_time: DateTime<Utc>,
) -> Result<Memory, FrontmatterError> {
    let parsed = parse(text)?;
    let title = parsed
        .get("title")
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or(FrontmatterError::MissingField("title"))?
        .to_string();
    let content = parsed.body.trim().to_string();
    if content.is_empty() {
        return Err(FrontmatterError::MissingField("content"));
    }
    let kind = parsed
        .get("kind")
        .and_then(MemoryKind::parse)
        .unwrap_or(MemoryKind::Fact);
    let pinned = parsed
        .get("pinned")
        .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "true" | "yes" | "1"));
    let time = |key: &'static str| -> Result<Option<DateTime<Utc>>, FrontmatterError> {
        match parsed.get(key).filter(|v| !v.is_empty()) {
            None => Ok(None),
            Some(v) => DateTime::parse_from_rfc3339(v)
                .map(|t| Some(t.with_timezone(&Utc)))
                .map_err(|_| FrontmatterError::BadTimestamp(key)),
        }
    };
    // Optional lifecycle fields never make a file unloadable: unparsable values are ignored.
    let lenient = |key: &str| -> Option<DateTime<Utc>> {
        let v = parsed.get(key)?.trim();
        if let Ok(t) = DateTime::parse_from_rfc3339(v) {
            return Some(t.with_timezone(&Utc));
        }
        let day = chrono::NaiveDate::parse_from_str(v, "%Y-%m-%d").ok()?;
        Some(day.succ_opt()?.and_hms_opt(0, 0, 0)?.and_utc())
    };
    let life = Lifecycle {
        valid_until: lenient("valid_until"),
        superseded_by: parsed
            .get("superseded_by")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        retired: lenient("retired"),
        last_used: lenient("last_used"),
        use_count: parsed
            .get("use_count")
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0),
    };
    let created = time("created")?;
    let updated = time("updated")?;
    let created_t = created.or(updated).unwrap_or(fallback_time);
    Ok(Memory {
        id: id.to_string(),
        title,
        kind,
        content,
        pinned,
        created: created_t,
        updated: updated.unwrap_or(created_t),
        life,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn sample() -> Memory {
        Memory {
            id: "prefers-metric-units".into(),
            title: "Prefers metric units: really".into(),
            kind: MemoryKind::Preference,
            content: "Uses Celsius.\n\n---\nStill content after a rule.".into(),
            pinned: true,
            created: Utc.with_ymd_and_hms(2026, 11, 26, 10, 0, 0).unwrap(),
            updated: Utc.with_ymd_and_hms(2026, 11, 27, 8, 30, 5).unwrap(),
            life: Lifecycle::default(),
        }
    }

    #[test]
    fn lifecycle_roundtrips_and_old_files_load() {
        let mut m = sample();
        m.life = Lifecycle {
            valid_until: Some(Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap()),
            superseded_by: Some("new-one".into()),
            retired: Some(Utc.with_ymd_and_hms(2027, 2, 1, 0, 0, 0).unwrap()),
            last_used: Some(Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap()),
            use_count: 7,
        };
        let text = memory_to_markdown(&m);
        assert_eq!(memory_from_markdown(&m.id, &text, Utc::now()).unwrap(), m);
        // A plain old file has no lifecycle keys and writes none back.
        let plain = memory_to_markdown(&sample());
        assert!(!plain.contains("use_count") && !plain.contains("superseded_by"));
        // Date-only and garbage values are tolerated.
        let odd = "---\ntitle: T\nvalid_until: 2026-12-31\nuse_count: lots\nretired: soon\n---\nb";
        let p = memory_from_markdown("x", odd, Utc::now()).unwrap();
        assert_eq!(
            p.life.valid_until,
            Some(Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap())
        );
        assert_eq!((p.life.use_count, p.life.retired), (0, None));
    }

    #[test]
    fn roundtrip() {
        let m = sample();
        let text = memory_to_markdown(&m);
        assert!(text.starts_with(
            "---\ntitle: Prefers metric units: really\nkind: preference\npinned: true\n"
        ));
        let back = memory_from_markdown(&m.id, &text, Utc::now()).unwrap();
        assert_eq!(back, m);
    }

    #[test]
    fn spec_example_parses() {
        let text = "---\ntitle: Prefers metric units\nkind: preference\npinned: false\ncreated: 2026-11-26T10:00:00Z\nupdated: 2026-11-26T10:00:00Z\n---\nUses Celsius and kilometres. Lives in Ho Chi Minh City.\n";
        let m = memory_from_markdown("x", text, Utc::now()).unwrap();
        assert_eq!(m.title, "Prefers metric units");
        assert_eq!(m.kind, MemoryKind::Preference);
        assert!(!m.pinned);
        assert_eq!(
            m.content,
            "Uses Celsius and kilometres. Lives in Ho Chi Minh City."
        );
    }

    #[test]
    fn crlf_and_bom_tolerated() {
        let text = "\u{feff}---\r\ntitle: Hi\r\n---\r\nBody\r\n";
        let m = memory_from_markdown("x", text, Utc::now()).unwrap();
        assert_eq!(m.title, "Hi");
        assert_eq!(m.content, "Body");
        assert_eq!(m.kind, MemoryKind::Fact);
    }

    #[test]
    fn malformed_inputs() {
        assert_eq!(
            parse("no header").unwrap_err(),
            FrontmatterError::MissingOpening
        );
        assert_eq!(parse("").unwrap_err(), FrontmatterError::MissingOpening);
        assert_eq!(
            parse("---\ntitle: x\n").unwrap_err(),
            FrontmatterError::MissingClosing
        );
        assert!(matches!(
            parse("---\nnot a pair\n---\nbody").unwrap_err(),
            FrontmatterError::BadLine(_)
        ));
        assert!(matches!(
            memory_from_markdown("x", "---\nkind: fact\n---\nbody", Utc::now()),
            Err(FrontmatterError::MissingField("title"))
        ));
        assert!(matches!(
            memory_from_markdown("x", "---\ntitle: t\n---\n  \n", Utc::now()),
            Err(FrontmatterError::MissingField("content"))
        ));
        assert!(matches!(
            memory_from_markdown("x", "---\ntitle: t\ncreated: yesterday\n---\nb", Utc::now()),
            Err(FrontmatterError::BadTimestamp("created"))
        ));
    }

    #[test]
    fn comments_blank_lines_and_unknown_keys_ignored() {
        let p = parse("---\n# note\n\ntitle: T\nextra: 1\n---\nbody").unwrap();
        assert_eq!(p.get("title"), Some("T"));
        assert_eq!(p.get("extra"), Some("1"));
        assert_eq!(p.body, "body");
    }

    #[test]
    fn write_flattens_newlines_in_values() {
        let out = write(&[("title", "a\nb")], "body");
        assert_eq!(out, "---\ntitle: a b\n---\nbody\n");
    }
}
