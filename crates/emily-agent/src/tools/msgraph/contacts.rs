//! `contacts_find`: phone numbers and email addresses from the user's Outlook contacts.
//!
//! Graph cannot search contact names with `contains`, so the contacts (up to a cap) are read
//! and matched here, ignoring case.

use std::time::Duration;

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::client::Graph;
use super::{clip, text_of};
use crate::error::AgentError;
use crate::tools::{Tool, ToolContext, str_field};

const SCRIPT_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_PEOPLE: usize = 5;
/// Contacts read in all (100 per page).
const MAX_CONTACTS: usize = 500;

const LIST_PATH: &str = "/me/contacts?$select=displayName,companyName,emailAddresses,mobilePhone,homePhones,businessPhones&$orderby=displayName&$top=100";

/// The `contacts_find` tool.
pub struct ContactsFind;

/// A labelled phone number or email address.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    l: String,
    v: String,
}

/// One person from the contacts. Deliberately only name, organisation, phones and emails:
/// notes and the like can hold text from other people.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Person {
    n: String,
    o: String,
    p: Vec<Entry>,
    e: Vec<Entry>,
}

/// The first [`MAX_PEOPLE`] matches and how many there are in all.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Lookup {
    total: usize,
    people: Vec<Person>,
}

fn person(c: &Value) -> Person {
    let mut phones = Vec::new();
    let mobile = text_of(c, "mobilePhone");
    if !mobile.is_empty() {
        phones.push(Entry {
            l: "mobile".into(),
            v: mobile.to_owned(),
        });
    }
    for (key, label) in [("homePhones", "home"), ("businessPhones", "work")] {
        for p in c.get(key).and_then(Value::as_array).into_iter().flatten() {
            if let Some(p) = p.as_str().filter(|p| !p.trim().is_empty()) {
                phones.push(Entry {
                    l: label.into(),
                    v: p.trim().to_owned(),
                });
            }
        }
    }
    let emails = c
        .get("emailAddresses")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let a = text_of(e, "address").trim();
            (!a.is_empty()).then(|| Entry {
                l: String::new(),
                v: a.to_owned(),
            })
        })
        .collect();
    Person {
        n: text_of(c, "displayName").to_owned(),
        o: text_of(c, "companyName").to_owned(),
        p: phones,
        e: emails,
    }
}

/// People whose name contains `query` (case-insensitive; every word of the query must appear).
fn find(contacts: &[Value], query: &str) -> Lookup {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut people: Vec<Person> = contacts
        .iter()
        .map(person)
        .filter(|p| {
            let name = p.n.to_lowercase();
            !words.is_empty() && words.iter().all(|w| name.contains(w.as_str()))
        })
        .collect();
    let total = people.len();
    people.truncate(MAX_PEOPLE);
    Lookup { total, people }
}

impl Lookup {
    fn truncated(&self) -> bool {
        self.total > self.people.len()
    }
}

fn format_people(found: &Lookup, query: &str) -> String {
    let people = &found.people;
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
        found.total,
        if found.total == 1 { "" } else { "s" }
    );
    if found.truncated() {
        out = format!(
            "{} contacts match; showing the first {} (use a fuller name to narrow it down):",
            found.total,
            people.len()
        );
    }
    for p in people {
        out.push_str(&format!("\n- {}", clip(&p.n, 80)));
        if !p.o.trim().is_empty() {
            out.push_str(&format!(" ({})", clip(p.o.trim(), 60)));
        }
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
            description: "Look up people in the user's Microsoft (Outlook) contacts by name and \
                          return their phone numbers and email addresses (up to 5 people). Use \
                          before drafting an email to someone by name."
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
        SCRIPT_TIMEOUT + Duration::from_secs(10)
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let name = str_field(&input, "name")?;
        let g = Graph::connect(ctx).await?;
        let contacts = g.get_all(LIST_PATH, MAX_CONTACTS).await?;
        Ok(format_people(&find(&contacts, name), name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::test_ctx;

    fn contacts() -> Vec<Value> {
        serde_json::from_str(
            r#"[
              {"displayName":"Ann Lee","companyName":"","mobilePhone":"+1 415 555 0100",
               "homePhones":[],"businessPhones":["+1 415 555 0111"],
               "emailAddresses":[{"name":"Ann","address":"ann@example.com"}],"id":"1"},
              {"displayName":"Anna Marie","companyName":"Acme","mobilePhone":null,
               "homePhones":["020 7946 0000"],"businessPhones":[],"emailAddresses":[]},
              {"displayName":"Bob","companyName":null,"mobilePhone":null,
               "homePhones":[],"businessPhones":[],"emailAddresses":[]}
            ]"#,
        )
        .unwrap()
    }

    #[test]
    fn people_are_read_from_graph_json() {
        let c = contacts();
        let ann = person(&c[0]);
        assert_eq!(ann.n, "Ann Lee");
        assert_eq!(ann.p.len(), 2);
        assert_eq!(
            ann.p[0],
            Entry {
                l: "mobile".into(),
                v: "+1 415 555 0100".into()
            }
        );
        assert_eq!(ann.p[1].l, "work");
        assert_eq!(ann.e[0].v, "ann@example.com");
        let anna = person(&c[1]);
        assert_eq!((anna.o.as_str(), anna.p[0].l.as_str()), ("Acme", "home"));
    }

    #[test]
    fn matching_ignores_case_and_word_order() {
        let c = contacts();
        assert_eq!(find(&c, "ANN").total, 2);
        assert_eq!(find(&c, "lee ann").total, 1);
        assert_eq!(find(&c, "zed").total, 0);
        assert_eq!(find(&c, "  ").total, 0);
    }

    #[test]
    fn formats_people() {
        let c = contacts();
        let out = format_people(&find(&c, "ann"), "ann");
        assert_eq!(
            out,
            "2 contacts found:\n\
             - Ann Lee; phone: mobile +1 415 555 0100, work +1 415 555 0111; email: ann@example.com\n\
             - Anna Marie (Acme); phone: home 020 7946 0000"
        );
        let out = format_people(&find(&c, "bob"), "bob");
        assert!(out.ends_with("- Bob; no phone or email on file"), "{out}");
        assert_eq!(
            format_people(&find(&c, "zed"), "zed"),
            "No contact matches \"zed\"."
        );
    }

    #[test]
    fn many_matches_are_cut_and_counted() {
        let many: Vec<Value> = (0..8)
            .map(|i| json!({"displayName": format!("Sam {i}"), "emailAddresses": []}))
            .collect();
        let found = find(&many, "sam");
        assert_eq!((found.total, found.people.len()), (8, 5));
        let out = format_people(&found, "sam");
        assert!(
            out.starts_with("8 contacts match; showing the first 5"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn arguments_and_sign_in_are_checked_first() {
        let ctx = test_ctx(&std::env::temp_dir());
        assert!(ContactsFind.call(json!({}), &ctx).await.is_err());
        let err = ContactsFind
            .call(json!({"name": "Ann"}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("emily account login"), "{err}");
        assert!(!ContactsFind.sensitive() && !ContactsFind.untrusted());
    }
}
