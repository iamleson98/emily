//! `mail_draft`: save a new draft in the user's Outlook Drafts folder for them to review.
//! Never sends: the sign-in does not even ask for the permission to send.

use std::time::Duration;

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::client::Graph;
use super::clip;
use crate::error::AgentError;
use crate::tools::{Tool, ToolContext, opt_str_field, str_field};

const SCRIPT_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_BODY_CHARS: usize = 20_000;

/// The `mail_draft` tool.
pub struct MailDraft;

/// Split a recipient list (commas or semicolons) into plain addresses; each must look like one.
fn addresses(field: &str, text: Option<&str>) -> Result<Vec<String>, AgentError> {
    let Some(text) = text else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for part in text.split([',', ';']) {
        let addr = part.trim();
        if addr.is_empty() {
            continue;
        }
        let plausible = addr.matches('@').count() == 1
            && !addr.starts_with('@')
            && !addr.ends_with('@')
            && !addr.contains(char::is_whitespace)
            && !addr.contains(['<', '>', '"']);
        if !plausible {
            return Err(AgentError::tool(format!(
                "`{addr}` in `{field}` is not an email address; look the person up with \
                 contacts_find first"
            )));
        }
        out.push(addr.to_owned());
    }
    Ok(out)
}

fn recipients(addrs: &[String]) -> Value {
    Value::Array(
        addrs
            .iter()
            .map(|a| json!({"emailAddress": {"address": a}}))
            .collect(),
    )
}

/// The JSON of a draft. `POST /me/messages` stores a message as a draft; it is not sent.
fn draft_body(subject: &str, body: &str, to: &[String], cc: &[String]) -> Value {
    json!({
        "subject": subject,
        "body": {"contentType": "text", "content": body},
        "toRecipients": recipients(to),
        "ccRecipients": recipients(cc),
    })
}

#[async_trait]
impl Tool for MailDraft {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "mail_draft".into(),
            description: "Save a new email draft, filled in, in the user's Outlook Drafts \
                          folder for them to review and send themselves. It never sends. `to` \
                          and `cc` must be email addresses (use contacts_find for names), \
                          comma-separated."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "to": {"type": "string", "description": "Recipient email address(es), comma-separated."},
                    "cc": {"type": "string", "description": "Cc email address(es), comma-separated."},
                    "subject": {"type": "string"},
                    "body": {"type": "string"}
                },
                "required": ["subject", "body"],
                "additionalProperties": false
            }),
        }
    }

    fn spoken_hint(&self, _input: &Value) -> Option<String> {
        Some("Drafting the email.".into())
    }

    fn timeout(&self) -> Duration {
        SCRIPT_TIMEOUT + Duration::from_secs(5)
    }

    fn sensitive(&self) -> bool {
        true
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let subject = str_field(&input, "subject")?;
        let body = str_field(&input, "body")?;
        if body.chars().count() > MAX_BODY_CHARS {
            return Err(AgentError::tool("the email body is too long"));
        }
        let to = addresses("to", opt_str_field(&input, "to"))?;
        let cc = addresses("cc", opt_str_field(&input, "cc"))?;
        let g = Graph::connect(ctx).await?;
        g.post("/me/messages", &draft_body(subject, body, &to, &cc))
            .await?;
        Ok(format!(
            "Saved a draft \"{}\" in the user's Outlook Drafts folder{}. It has not been sent; \
             the user reviews and sends it.",
            clip(subject, 100),
            if to.is_empty() {
                String::new()
            } else {
                format!(" to {}", to.join(", "))
            }
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::test_ctx;

    #[test]
    fn address_lists_are_validated() {
        assert_eq!(
            addresses("to", Some("a@x.com, b@y.org;c@z.net")).unwrap(),
            ["a@x.com", "b@y.org", "c@z.net"]
        );
        assert!(addresses("to", None).unwrap().is_empty());
        for bad in ["Ann", "a@@b", "a b@c.com", "<a@b.com>", "@b.com", "a@"] {
            assert!(addresses("to", Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_draft_json_is_a_plain_text_message_with_recipients() {
        let body = draft_body(
            "Lunch",
            "See you at 12.",
            &["a@x.com".into()],
            &["b@y.org".into(), "c@z.net".into()],
        );
        assert_eq!(body["subject"], "Lunch");
        assert_eq!(body["body"]["contentType"], "text");
        assert_eq!(
            body["toRecipients"][0]["emailAddress"]["address"],
            "a@x.com"
        );
        assert_eq!(
            body["ccRecipients"][1]["emailAddress"]["address"],
            "c@z.net"
        );
        let empty = draft_body("s", "b", &[], &[]);
        assert_eq!(empty["toRecipients"], json!([]));
    }

    #[test]
    fn this_file_never_asks_graph_to_send() {
        // The code part of the file (before the tests) has no send request.
        let src = include_str!("mail.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        assert!(!code.contains("/send") && !code.contains("sendMail"));
        assert_eq!(code.matches("g.post(").count(), 1);
        assert!(code.contains("\"/me/messages\""));
    }

    #[tokio::test]
    async fn arguments_are_validated_before_any_request() {
        let ctx = test_ctx(&std::env::temp_dir());
        assert!(MailDraft.call(json!({"subject": "s"}), &ctx).await.is_err());
        let err = MailDraft
            .call(json!({"subject": "s", "body": "b", "to": "Ann"}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not an email address"), "{err}");
        let err = MailDraft
            .call(json!({"subject": "s", "body": "b"}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("emily account login"), "{err}");
        assert!(MailDraft.sensitive() && !MailDraft.untrusted());
    }
}
