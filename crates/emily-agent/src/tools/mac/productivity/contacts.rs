//! `contacts_find`: phone numbers and email addresses from the Contacts app.

use std::time::Duration;

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::osa::{self, Lang};
use super::{clip, parse_json, script};
use crate::error::AgentError;
use crate::tools::{Tool, ToolContext, str_field};

const SCRIPT_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_PEOPLE: usize = 5;

const FIND_JS: &str = r#"
function clean(label) {
  return String(label || '').replace(/_\$!<|>!\$_/g, '');
}
function run(argv) {
  var app = Application('Contacts');
  var found = app.people.whose({ name: { _contains: argv[0] } })();
  var out = [];
  for (var i = 0; i < found.length && i < 5; i++) {
    var p = found[i], phones = [], emails = [];
    var ps = p.phones();
    for (var j = 0; j < ps.length; j++) {
      phones.push({ l: clean(ps[j].label()), v: ps[j].value() });
    }
    var es = p.emails();
    for (var k = 0; k < es.length; k++) {
      emails.push({ l: clean(es[k].label()), v: es[k].value() });
    }
    out.push({ n: p.name(), p: phones, e: emails });
  }
  return JSON.stringify(out);
}
"#;

/// The `contacts_find` tool.
pub struct ContactsFind;

/// A labelled phone number or email address.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub(super) struct Entry {
    pub l: String,
    pub v: String,
}

/// One person from Contacts.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub(super) struct Person {
    pub n: String,
    pub p: Vec<Entry>,
    pub e: Vec<Entry>,
}

/// Look people up by (part of) their name: up to [`MAX_PEOPLE`].
pub(super) async fn lookup(name: &str) -> Result<Vec<Person>, AgentError> {
    let out = osa::run(Lang::JavaScript, &script(FIND_JS), &[name], SCRIPT_TIMEOUT).await?;
    let mut people: Vec<Person> = parse_json(&out)?;
    people.truncate(MAX_PEOPLE);
    Ok(people)
}

fn format_people(people: &[Person], query: &str) -> String {
    if people.is_empty() {
        return format!("No contact matches \"{}\".", clip(query, 60));
    }
    let list = |entries: &[Entry]| {
        entries
            .iter()
            .map(|e| {
                if e.l.is_empty() {
                    e.v.clone()
                } else {
                    format!("{} {}", e.l.to_lowercase(), e.v)
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut out = format!(
        "{} contact{} found:",
        people.len(),
        if people.len() == 1 { "" } else { "s" }
    );
    for p in people {
        out.push_str(&format!("\n- {}", clip(&p.n, 80)));
        if !p.p.is_empty() {
            out.push_str(&format!("; phone: {}", list(&p.p)));
        }
        if !p.e.is_empty() {
            out.push_str(&format!("; email: {}", list(&p.e)));
        }
        if p.p.is_empty() && p.e.is_empty() {
            out.push_str("; no phone or email on file");
        }
    }
    out
}

#[async_trait]
impl Tool for ContactsFind {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "contacts_find".into(),
            description: "Look up people in the user's Contacts by name and return their phone \
                          numbers and email addresses (up to 5 people). Use before drafting an \
                          email or sending a message to someone by name."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {"name": {"type": "string", "description": "Full or partial name."}},
                "required": ["name"],
                "additionalProperties": false
            }),
        }
    }

    fn spoken_hint(&self, _input: &Value) -> Option<String> {
        Some("Looking that up in your contacts.".into())
    }

    fn timeout(&self) -> Duration {
        SCRIPT_TIMEOUT + Duration::from_secs(5)
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        let name = str_field(&input, "name")?;
        Ok(format_people(&lookup(name).await?, name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::test_ctx;

    fn entry(l: &str, v: &str) -> Entry {
        Entry {
            l: l.into(),
            v: v.into(),
        }
    }

    #[test]
    fn script_compiles() {
        super::super::assert_compiles(Lang::JavaScript, &script(FIND_JS));
    }

    #[test]
    fn formats_people() {
        let people = vec![
            Person {
                n: "Ann Lee".into(),
                p: vec![entry("Mobile", "+1 415 555 0100")],
                e: vec![entry("", "ann@example.com")],
            },
            Person {
                n: "Anna".into(),
                p: vec![],
                e: vec![],
            },
        ];
        assert_eq!(
            format_people(&people, "ann"),
            "2 contacts found:\n- Ann Lee; phone: mobile +1 415 555 0100; email: ann@example.com\n- Anna; no phone or email on file"
        );
        assert_eq!(format_people(&[], "zed"), "No contact matches \"zed\".");
    }

    #[test]
    fn parses_script_output() {
        let p: Vec<Person> =
            parse_json(r#"[{"n":"A","p":[{"l":"home","v":"1"}],"e":[]}]"#).unwrap();
        assert_eq!(p[0].p[0], entry("home", "1"));
    }

    #[tokio::test]
    async fn needs_a_name() {
        let ctx = test_ctx(&std::env::temp_dir());
        assert!(ContactsFind.call(json!({}), &ctx).await.is_err());
        assert!(!ContactsFind.sensitive() && !ContactsFind.untrusted());
    }
}
