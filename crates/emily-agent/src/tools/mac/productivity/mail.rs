//! `mail_draft`: open a new draft in Mail for the user to review. Never sends.

use std::time::Duration;

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::super::osa::{self, Lang};
use super::{clip, script};
use crate::error::AgentError;
use crate::tools::{Tool, ToolContext, opt_str_field, str_field};

const SCRIPT_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_BODY_CHARS: usize = 20_000;

/// Creates a visible outgoing message and does nothing else: there is no `send` in this script.
const DRAFT_JS: &str = r#"
function run(argv) {
  var subject = argv[0], body = argv[1];
  var to = argv[2] ? argv[2].split(',') : [];
  var cc = argv[3] ? argv[3].split(',') : [];
  var app = Application('Mail');
  var msg = app.OutgoingMessage({ subject: subject, content: body, visible: true });
  app.outgoingMessages.push(msg);
  for (var i = 0; i < to.length; i++) {
    msg.toRecipients.push(app.Recipient({ address: to[i] }));
  }
  for (var j = 0; j < cc.length; j++) {
    msg.ccRecipients.push(app.Recipient({ address: cc[j] }));
  }
  app.activate();
  return 'ok';
}
"#;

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

#[async_trait]
impl Tool for MailDraft {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "mail_draft".into(),
            description: "Open a new email draft in the Mail app, filled in, for the user to \
                          review and send themselves. It never sends. `to` and `cc` must be \
                          email addresses (use contacts_find for names), comma-separated."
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

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        let subject = str_field(&input, "subject")?;
        let body = str_field(&input, "body")?;
        if body.chars().count() > MAX_BODY_CHARS {
            return Err(AgentError::tool("the email body is too long"));
        }
        let to = addresses("to", opt_str_field(&input, "to"))?;
        let cc = addresses("cc", opt_str_field(&input, "cc"))?;
        osa::run(
            Lang::JavaScript,
            &script(DRAFT_JS),
            &[subject, body, &to.join(","), &cc.join(",")],
            SCRIPT_TIMEOUT,
        )
        .await?;
        Ok(format!(
            "Opened a draft \"{}\" in Mail{}. It has not been sent; the user reviews and sends it.",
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
    fn script_compiles_and_cannot_send() {
        super::super::assert_compiles(Lang::JavaScript, &script(DRAFT_JS));
        assert!(!DRAFT_JS.contains("send"));
    }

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

    #[tokio::test]
    async fn arguments_are_validated_before_any_script_runs() {
        let ctx = test_ctx(&std::env::temp_dir());
        assert!(MailDraft.call(json!({"subject": "s"}), &ctx).await.is_err());
        assert!(
            MailDraft
                .call(json!({"subject": "s", "body": "b", "to": "Ann"}), &ctx)
                .await
                .is_err()
        );
        assert!(MailDraft.sensitive() && !MailDraft.untrusted());
    }
}
