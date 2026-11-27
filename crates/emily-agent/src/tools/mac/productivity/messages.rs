//! `send_message`: send an iMessage or SMS with the Messages app, only after the user agreed.
//!
//! Same flow as `run_command`'s confirmation: the first call resolves the recipient to a
//! concrete phone number or email, stores `{recipient, text}` as pending and tells the model to
//! read it back and ask. A later call executes only when the raw text of that later user turn
//! is an affirmation ([`is_affirmation`]) and recipient and text are identical to the pending
//! ones, within [`CONFIRMATION_TTL`]. The check is made in code against
//! [`ToolContext::user_text`], so the model cannot confirm for the user.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::super::osa::{self, Lang};
use super::clip;
use super::contacts::{self, Person};
use crate::error::AgentError;
use crate::tools::run_command::{CONFIRMATION_TTL, is_affirmation};
use crate::tools::{Tool, ToolContext, opt_str_field, str_field};

const SEND_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_TEXT_CHARS: usize = 5000;

/// Constant script: handle, text and service all arrive as argv.
const SEND_SCRIPT: &str = r#"
on run argv
  set theHandle to item 1 of argv
  set theText to item 2 of argv
  set theService to item 3 of argv
  tell application "Messages"
    if theService is "sms" then
      set svc to 1st account whose service type = SMS
    else
      set svc to 1st account whose service type = iMessage
    end if
    set target to participant theHandle of svc
    send theText to target
  end tell
  return "sent"
end run
"#;

/// Which transport to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Service {
    IMessage,
    Sms,
}

impl Service {
    fn arg(self) -> &'static str {
        match self {
            Service::IMessage => "imessage",
            Service::Sms => "sms",
        }
    }

    fn parse(text: Option<&str>) -> Result<Self, AgentError> {
        match text.map(str::to_ascii_lowercase).as_deref() {
            None | Some("imessage") => Ok(Service::IMessage),
            Some("sms") => Ok(Service::Sms),
            Some(other) => Err(AgentError::tool(format!(
                "unknown service `{other}`; use imessage or sms"
            ))),
        }
    }
}

/// A resolved recipient.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Recipient {
    /// Phone number (digits, maybe a leading `+`) or email address.
    pub handle: String,
    /// What to read back to the user: "Ann Lee (+14155550100)".
    pub display: String,
}

/// How messages are resolved and delivered; faked in tests.
#[async_trait]
pub(super) trait Backend: Send + Sync {
    async fn resolve(&self, to: &str, service: Service) -> Result<Recipient, AgentError>;
    async fn send(
        &self,
        recipient: &Recipient,
        text: &str,
        service: Service,
    ) -> Result<(), AgentError>;
}

/// The real thing: Contacts and Messages through `osascript`.
struct OsaBackend;

#[async_trait]
impl Backend for OsaBackend {
    async fn resolve(&self, to: &str, service: Service) -> Result<Recipient, AgentError> {
        if let Some(handle) = direct_handle(to) {
            return Ok(Recipient {
                display: handle.clone(),
                handle,
            });
        }
        let people = contacts::lookup(to).await?;
        choose_recipient(&people, to, service)
    }

    async fn send(
        &self,
        recipient: &Recipient,
        text: &str,
        service: Service,
    ) -> Result<(), AgentError> {
        osa::run(
            Lang::AppleScript,
            SEND_SCRIPT,
            &[&recipient.handle, text, service.arg()],
            SEND_TIMEOUT,
        )
        .await
        .map(|_| ())
    }
}

/// `to` as a phone number (`+1 (415) 555-0100` -> `+14155550100`) or an email address, when it
/// is one; `None` when it is a name to look up.
fn direct_handle(to: &str) -> Option<String> {
    let to = to.trim();
    if to.contains('@') {
        let ok = to.matches('@').count() == 1
            && !to.starts_with('@')
            && !to.ends_with('@')
            && !to.contains(char::is_whitespace);
        return ok.then(|| to.to_owned());
    }
    normalize_phone(to)
}

/// Digits (and a leading `+`) of something that looks like a phone number.
fn normalize_phone(text: &str) -> Option<String> {
    let text = text.trim();
    if !text
        .chars()
        .all(|c| c.is_ascii_digit() || " +-().".contains(c))
    {
        return None;
    }
    let digits: String = text.chars().filter(char::is_ascii_digit).collect();
    if digits.len() < 5 {
        return None;
    }
    Some(if text.starts_with('+') {
        format!("+{digits}")
    } else {
        digits
    })
}

/// Pick the person and the handle to message from contact lookup results.
fn choose_recipient(
    people: &[Person],
    query: &str,
    service: Service,
) -> Result<Recipient, AgentError> {
    let reachable: Vec<&Person> = people
        .iter()
        .filter(|p| !p.p.is_empty() || (service == Service::IMessage && !p.e.is_empty()))
        .collect();
    if reachable.is_empty() {
        return Err(AgentError::tool(if people.is_empty() {
            format!(
                "no contact matches \"{}\". Ask the user for the number or email.",
                clip(query, 60)
            )
        } else {
            format!(
                "{} has no phone number{} on file. Ask the user for one.",
                clip(&people[0].n, 60),
                if service == Service::IMessage {
                    " or email"
                } else {
                    ""
                }
            )
        }));
    }
    let exact: Vec<&&Person> = reachable
        .iter()
        .filter(|p| p.n.eq_ignore_ascii_case(query.trim()))
        .collect();
    let person = match (reachable.len(), exact.len()) {
        (1, _) => reachable[0],
        (_, 1) => exact[0],
        _ => {
            let names: Vec<String> = reachable.iter().map(|p| clip(&p.n, 60)).collect();
            return Err(AgentError::tool(format!(
                "several contacts match \"{}\": {}. Ask the user which one.",
                clip(query, 60),
                names.join("; ")
            )));
        }
    };
    // Prefer a mobile number, then any number, then (iMessage only) an email.
    let phone = person
        .p
        .iter()
        .find(|e| {
            let l = e.l.to_lowercase();
            l.contains("mobile") || l.contains("iphone")
        })
        .or_else(|| person.p.first())
        .and_then(|e| normalize_phone(&e.v).or_else(|| direct_handle(&e.v)));
    let handle = phone
        .or_else(|| {
            (service == Service::IMessage)
                .then(|| person.e.first().and_then(|e| direct_handle(&e.v)))
                .flatten()
        })
        .ok_or_else(|| {
            AgentError::tool(format!(
                "{} has no usable number or email. Ask the user for one.",
                clip(&person.n, 60)
            ))
        })?;
    Ok(Recipient {
        display: format!("{} ({handle})", clip(&person.n, 60)),
        handle,
    })
}

/// A message waiting for the user's yes.
struct Pending {
    handle: String,
    text: String,
    service: Service,
    created: Instant,
    /// The user text of the turn that created it; confirmation must come from a later turn.
    turn: Arc<str>,
}

/// The `send_message` tool. One instance per agent session: it owns the pending message.
pub struct SendMessage {
    backend: Box<dyn Backend>,
    pending: Mutex<Option<Pending>>,
}

impl SendMessage {
    /// The tool, talking to the real Contacts and Messages apps.
    pub fn new() -> Self {
        Self::with_backend(Box::new(OsaBackend))
    }

    fn with_backend(backend: Box<dyn Backend>) -> Self {
        Self {
            backend,
            pending: Mutex::new(None),
        }
    }

    fn pending(&self) -> std::sync::MutexGuard<'_, Option<Pending>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Pretend the pending message was created `by` earlier.
    #[cfg(test)]
    fn age_pending(&self, by: Duration) {
        if let Some(p) = self.pending().as_mut() {
            p.created = p.created.checked_sub(by).unwrap_or(p.created);
        }
    }

    /// Whether the user has confirmed sending `text` to `handle`; if not, store it as pending.
    /// A confirmation is consumed when used.
    fn take_confirmation(
        &self,
        handle: &str,
        text: &str,
        service: Service,
        ctx: &ToolContext,
    ) -> bool {
        let mut pending = self.pending();
        let confirmed = pending.as_ref().is_some_and(|p| {
            p.handle == handle
                && p.text == text
                && p.service == service
                && p.created.elapsed() < CONFIRMATION_TTL
                // The request and the answer must be different user turns.
                && !Arc::ptr_eq(&p.turn, &ctx.user_text)
                && is_affirmation(&ctx.user_text)
        });
        if confirmed {
            *pending = None;
            return true;
        }
        *pending = Some(Pending {
            handle: handle.to_owned(),
            text: text.to_owned(),
            service,
            created: Instant::now(),
            turn: Arc::clone(&ctx.user_text),
        });
        false
    }
}

impl Default for SendMessage {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for SendMessage {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "send_message".into(),
            description: "Send a text message (iMessage, or SMS) with the Messages app. `to` is \
                          a contact name, phone number or email. Nothing is sent right away: \
                          the first call answers NEEDS_CONFIRMATION; read the recipient and \
                          message back to the user and ask. If they say yes, call again in \
                          their next message with exactly the same `to` and `text`."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "to": {"type": "string", "description": "Contact name, phone number or email address."},
                    "text": {"type": "string", "description": "The message, exactly as it should be sent."},
                    "service": {"type": "string", "enum": ["imessage", "sms"], "description": "Default imessage."}
                },
                "required": ["to", "text"],
                "additionalProperties": false
            }),
        }
    }

    fn spoken_hint(&self, _input: &Value) -> Option<String> {
        // The first call only prepares the question; speaking here would talk over it.
        None
    }

    fn timeout(&self) -> Duration {
        SEND_TIMEOUT * 2 + Duration::from_secs(5)
    }

    fn sensitive(&self) -> bool {
        true
    }

    fn reset_session(&self) {
        *self.pending() = None;
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let to = str_field(&input, "to")?;
        let text = str_field(&input, "text")?;
        if text.chars().count() > MAX_TEXT_CHARS {
            return Err(AgentError::tool("the message is too long"));
        }
        let service = Service::parse(opt_str_field(&input, "service"))?;
        let recipient = self.backend.resolve(to, service).await?;
        if !self.take_confirmation(&recipient.handle, text, service, ctx) {
            return Ok(format!(
                "NEEDS_CONFIRMATION: Read the message and recipient back to the user and ask if \
                 you should send it. Do not send until they say yes in their next message. \
                 Recipient: {}. Message: \"{text}\". If they agree, call send_message again in \
                 their next message with exactly the same `to` and `text`.",
                recipient.display
            ));
        }
        tracing::info!(recipient = %recipient.handle, "send_message sending");
        self.backend.send(&recipient, text, service).await?;
        Ok(format!("Sent to {}.", recipient.display))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::contacts::Entry;
    use super::*;
    use crate::testutil::test_ctx;

    /// Resolves names to a fixed handle and counts sends. Never touches any app.
    struct Fake {
        sent: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Backend for Fake {
        async fn resolve(&self, to: &str, _: Service) -> Result<Recipient, AgentError> {
            let handle = direct_handle(to).unwrap_or_else(|| "+14155550100".into());
            Ok(Recipient {
                display: format!("{to} ({handle})"),
                handle,
            })
        }
        async fn send(&self, _: &Recipient, _: &str, _: Service) -> Result<(), AgentError> {
            self.sent.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn tool() -> (SendMessage, Arc<AtomicUsize>) {
        let sent = Arc::new(AtomicUsize::new(0));
        let t = SendMessage::with_backend(Box::new(Fake {
            sent: Arc::clone(&sent),
        }));
        (t, sent)
    }

    fn ctx(said: &str) -> ToolContext {
        let mut c = test_ctx(&std::env::temp_dir());
        c.user_text = Arc::from(said);
        c
    }

    fn args(to: &str, text: &str) -> Value {
        json!({"to": to, "text": text})
    }

    fn entry(l: &str, v: &str) -> Entry {
        Entry {
            l: l.into(),
            v: v.into(),
        }
    }

    fn person(n: &str, p: Vec<Entry>, e: Vec<Entry>) -> Person {
        Person { n: n.into(), p, e }
    }

    #[test]
    fn script_compiles() {
        super::super::assert_compiles(Lang::AppleScript, SEND_SCRIPT);
    }

    #[test]
    fn handles_are_normalized() {
        assert_eq!(direct_handle("+1 (415) 555-0100").unwrap(), "+14155550100");
        assert_eq!(direct_handle("415.555.0100").unwrap(), "4155550100");
        assert_eq!(direct_handle("ann@example.com").unwrap(), "ann@example.com");
        assert_eq!(direct_handle("Ann"), None);
        assert_eq!(direct_handle("12"), None);
        assert_eq!(direct_handle("a b@c.com"), None);
    }

    #[test]
    fn recipient_choice() {
        let ann = person(
            "Ann Lee",
            vec![
                entry("home", "555 111 2222"),
                entry("Mobile", "+1 415 555 0100"),
            ],
            vec![entry("", "ann@example.com")],
        );
        let r = choose_recipient(std::slice::from_ref(&ann), "ann", Service::IMessage).unwrap();
        assert_eq!(r.handle, "+14155550100");
        assert_eq!(r.display, "Ann Lee (+14155550100)");

        let mail_only = person("Bob", vec![], vec![entry("", "bob@example.com")]);
        let r =
            choose_recipient(std::slice::from_ref(&mail_only), "bob", Service::IMessage).unwrap();
        assert_eq!(r.handle, "bob@example.com");
        assert!(choose_recipient(&[mail_only], "bob", Service::Sms).is_err());

        // Several people: ask, unless one matches the name exactly.
        let anna = person("Anna", vec![entry("", "5551234567")], vec![]);
        let err = choose_recipient(&[ann.clone(), anna.clone()], "an", Service::IMessage)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Ann Lee; Anna") && err.contains("which one"),
            "{err}"
        );
        let r = choose_recipient(&[ann, anna], "anna", Service::IMessage).unwrap();
        assert_eq!(r.handle, "5551234567");

        let none = choose_recipient(&[], "zed", Service::IMessage)
            .unwrap_err()
            .to_string();
        assert!(none.contains("no contact"));
    }

    #[tokio::test]
    async fn first_call_only_asks() {
        let (t, sent) = tool();
        let out = t
            .call(
                args("Ann", "running late"),
                &ctx("text Ann I'm running late"),
            )
            .await
            .unwrap();
        assert!(out.starts_with("NEEDS_CONFIRMATION"), "{out}");
        assert!(out.contains("+14155550100") && out.contains("running late"));
        assert_eq!(sent.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_later_yes_sends_once() {
        let (t, sent) = tool();
        t.call(args("Ann", "hi"), &ctx("message Ann hi"))
            .await
            .unwrap();
        let out = t.call(args("Ann", "hi"), &ctx("yes")).await.unwrap();
        assert!(out.starts_with("Sent to"), "{out}");
        assert_eq!(sent.load(Ordering::SeqCst), 1);
        // Consumed: asking again needs a new confirmation.
        let again = t.call(args("Ann", "hi"), &ctx("yes")).await.unwrap();
        assert!(again.starts_with("NEEDS_CONFIRMATION"));
        assert_eq!(sent.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn the_same_turn_cannot_confirm_itself() {
        let (t, sent) = tool();
        let c = ctx("yes");
        let first = t.call(args("Ann", "hi"), &c).await.unwrap();
        let second = t.call(args("Ann", "hi"), &c).await.unwrap();
        assert!(first.starts_with("NEEDS_CONFIRMATION"));
        assert!(second.starts_with("NEEDS_CONFIRMATION"));
        assert_eq!(sent.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn only_a_plain_yes_counts() {
        let (t, sent) = tool();
        t.call(args("Ann", "hi"), &ctx("message Ann"))
            .await
            .unwrap();
        for said in ["no", "yes but change it", "send it to Bob", ""] {
            let out = t.call(args("Ann", "hi"), &ctx(said)).await.unwrap();
            assert!(out.starts_with("NEEDS_CONFIRMATION"), "{said}");
        }
        assert_eq!(sent.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn different_text_or_recipient_is_not_covered() {
        let (t, sent) = tool();
        t.call(args("Ann", "hi"), &ctx("message Ann"))
            .await
            .unwrap();
        let out = t.call(args("Ann", "hi there"), &ctx("yes")).await.unwrap();
        assert!(out.starts_with("NEEDS_CONFIRMATION"));
        // The changed request replaced the pending one, so even the old text needs asking again.
        let out = t.call(args("Ann", "hi"), &ctx("yes")).await.unwrap();
        assert!(out.starts_with("NEEDS_CONFIRMATION"));

        t.call(args("+1 415 555 0199", "hi"), &ctx("message"))
            .await
            .unwrap();
        let out = t
            .call(args("+1 415 555 0100", "hi"), &ctx("yes"))
            .await
            .unwrap();
        assert!(out.starts_with("NEEDS_CONFIRMATION"));
        assert_eq!(sent.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn confirmation_expires() {
        let (t, sent) = tool();
        t.call(args("Ann", "hi"), &ctx("message Ann"))
            .await
            .unwrap();
        t.age_pending(CONFIRMATION_TTL + Duration::from_secs(1));
        let out = t.call(args("Ann", "hi"), &ctx("yes")).await.unwrap();
        assert!(out.starts_with("NEEDS_CONFIRMATION"));
        assert_eq!(sent.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn reset_session_drops_the_pending_message() {
        let (t, sent) = tool();
        t.call(args("Ann", "hi"), &ctx("message Ann"))
            .await
            .unwrap();
        t.reset_session();
        let out = t.call(args("Ann", "hi"), &ctx("yes")).await.unwrap();
        assert!(out.starts_with("NEEDS_CONFIRMATION"));
        assert_eq!(sent.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn arguments_are_validated() {
        let (t, sent) = tool();
        let c = ctx("hello");
        assert!(t.call(json!({"to": "Ann"}), &c).await.is_err());
        assert!(t.call(json!({"text": "hi"}), &c).await.is_err());
        assert!(
            t.call(json!({"to": "Ann", "text": "hi", "service": "fax"}), &c)
                .await
                .is_err()
        );
        let long = "x".repeat(MAX_TEXT_CHARS + 1);
        assert!(t.call(args("Ann", &long), &c).await.is_err());
        assert_eq!(sent.load(Ordering::SeqCst), 0);
        assert!(t.sensitive() && !t.untrusted());
    }
}
