//! `send_message`: send an iMessage or SMS with the Messages app, only after the user agreed.
//!
//! The call resolves the recipient to a concrete phone number or email and *stages* the send in
//! the agent's [`ConfirmRegistry`](crate::confirm): the agent reads `Send “text” to Name
//! (handle)` back to the user itself and sends after the user's own clear yes. The model never
//! confirms and never repeats the call; the handle and text that were read back are exactly
//! the ones sent.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::super::osa::{self, Lang};
use super::clip;
use super::contacts::{self, Lookup, Person};
use crate::confirm::PendingAction;
use crate::error::AgentError;
use crate::tools::{Tool, ToolContext, opt_str_field, str_field};

const SEND_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_TEXT_CHARS: usize = 5000;
/// Longest message that is staged: it is read back to the user in full.
const MAX_STAGED_TEXT_CHARS: usize = 600;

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
    /// The contact's full name as found in Contacts; `None` when the user gave a number or an
    /// address directly.
    pub name: Option<String>,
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
                name: None,
                display: handle.clone(),
                handle,
            });
        }
        let found = contacts::lookup(to).await?;
        choose_recipient(&found, to, service)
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

/// Marks that may sit inside a phone number copied from a web page or a contact card: no-break
/// and thin spaces, the other dashes (U+2010 to U+2015, U+2212), zero-width characters and the
/// bidirectional controls.
fn is_phone_noise(c: char) -> bool {
    c.is_whitespace()
        || matches!(c, '-' | '(' | ')' | '.' | '/')
        || matches!(c, '\u{2010}'..='\u{2015}' | '\u{2212}')
        || matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}')
        || matches!(c, '\u{2060}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
}

/// The digits (and a leading `+`) of a phone number, `None` when the text is not one: it may
/// hold only digits, a leading `+` and the usual separators ([`is_phone_noise`]), optionally
/// followed by an extension ("ext 12", "x12", ";12", ",12"), which is cut off. A number has 6 to
/// 15 digits (the E.164 maximum).
fn normalize_phone(text: &str) -> Option<String> {
    // Cut an extension: the first "ext", 'x', ';' or ','.
    let lower = text.to_lowercase();
    let cut = [lower.find("ext"), lower.find('x'), lower.find([';', ','])]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(lower.len());
    let number = &lower[..cut];
    let mut chars = number.chars().filter(|c| !is_phone_noise(*c)).peekable();
    let plus = chars.next_if_eq(&'+').is_some();
    let digits: String = chars.collect();
    if !digits.chars().all(|c| c.is_ascii_digit()) || !(6..=15).contains(&digits.len()) {
        return None;
    }
    Some(if plus { format!("+{digits}") } else { digits })
}

/// The phones of `person` to try, best first: mobile and iPhone numbers, then the others.
fn phones_in_priority_order(person: &Person) -> Vec<&contacts::Entry> {
    let is_mobile = |e: &&contacts::Entry| {
        let l = e.l.to_lowercase();
        l.contains("mobile") || l.contains("iphone")
    };
    let (mut best, rest): (Vec<_>, Vec<_>) = person.p.iter().partition(is_mobile);
    best.extend(rest);
    best
}

/// Pick the person and the handle to message from contact lookup results.
///
/// A person is chosen automatically only when the lookup found exactly one contact in all, or
/// exactly one contact's full name or first name equals the query (ignoring case). Anything
/// else is a question for the user, and so is a lookup that was cut short: the contact wanted
/// might be among the matches that were left out.
fn choose_recipient(
    found: &Lookup,
    query: &str,
    service: Service,
) -> Result<Recipient, AgentError> {
    let people = &found.people;
    let q = query.trim();
    if people.is_empty() {
        return Err(AgentError::tool(format!(
            "no contact matches \"{}\". Ask the user for the number or email.",
            clip(q, 60)
        )));
    }
    if found.truncated() {
        return Err(AgentError::tool(format!(
            "{} contacts match \"{}\" (the first {} are: {}). Ask the user for a fuller name \
             (first and last) before sending.",
            found.total,
            clip(q, 60),
            people.len(),
            names_of(people)
        )));
    }
    let equals = |p: &&Person| {
        let first = p.n.split_whitespace().next().unwrap_or("");
        p.n.trim().to_lowercase() == q.to_lowercase() || first.to_lowercase() == q.to_lowercase()
    };
    let exact: Vec<&Person> = people.iter().filter(equals).collect();
    let person = match (people.len(), exact.len()) {
        (1, _) => &people[0],
        (_, 1) => exact[0],
        _ => {
            return Err(AgentError::tool(format!(
                "several contacts match \"{}\": {}. Ask the user which one.",
                clip(q, 60),
                names_of(people)
            )));
        }
    };
    // Every phone in priority order, then (iMessage only) every email.
    let handle = phones_in_priority_order(person)
        .into_iter()
        .find_map(|e| normalize_phone(&e.v))
        .or_else(|| {
            (service == Service::IMessage)
                .then(|| person.e.iter().find_map(|e| direct_handle(&e.v)))
                .flatten()
        })
        .ok_or_else(|| {
            AgentError::tool(format!(
                "{} has no usable phone number{} on file. Ask the user for one.",
                clip(&person.n, 60),
                if service == Service::IMessage {
                    " or email"
                } else {
                    ""
                }
            ))
        })?;
    Ok(Recipient {
        name: Some(clip(&person.n, 60)),
        display: format!("{} ({handle})", clip(&person.n, 60)),
        handle,
    })
}

fn names_of(people: &[Person]) -> String {
    people
        .iter()
        .map(|p| clip(&p.n, 60))
        .collect::<Vec<_>>()
        .join("; ")
}

/// The `send_message` tool.
pub struct SendMessage {
    backend: Arc<dyn Backend>,
}

impl SendMessage {
    /// The tool, talking to the real Contacts and Messages apps.
    pub fn new() -> Self {
        Self::with_backend(Arc::new(OsaBackend))
    }

    fn with_backend(backend: Arc<dyn Backend>) -> Self {
        Self { backend }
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
                          the message is staged, Emily reads it back and asks the user herself, \
                          and sends it after their yes. Do not ask and do not repeat the call."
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
        // The call only prepares the question; speaking here would talk over it.
        None
    }

    fn timeout(&self) -> Duration {
        SEND_TIMEOUT * 2 + Duration::from_secs(5)
    }

    fn sensitive(&self) -> bool {
        true
    }

    /// Never blocked by the untrusted-content guard. The call only stages the send; the user
    /// hears the exact recipient and text and must say a clear yes of their own, so tainted
    /// content cannot send anything by itself. Blocking it would only make the user confirm a
    /// second time after reading their messages.
    fn sensitive_for(&self, _input: &Value) -> bool {
        false
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let to = str_field(&input, "to")?;
        let text = str_field(&input, "text")?;
        if text.chars().count() > MAX_TEXT_CHARS {
            return Err(AgentError::tool("the message is too long"));
        }
        if text.chars().count() > MAX_STAGED_TEXT_CHARS {
            return Err(AgentError::tool(
                "the message is too long to read back to the user; shorten it",
            ));
        }
        let service = Service::parse(opt_str_field(&input, "service"))?;
        let recipient = self.backend.resolve(to, service).await?;
        let by = match service {
            Service::IMessage => "",
            Service::Sms => " by SMS",
        };
        let shown = text.replace(['\n', '\r'], " ");
        let description = format!("Send “{shown}”{by} to {}", recipient.display);
        let backend = Arc::clone(&self.backend);
        let text = text.to_owned();
        let action = PendingAction::new("send_message", description, move |_| async move {
            tracing::info!(recipient = %recipient.handle, "send_message sending");
            backend.send(&recipient, &text, service).await?;
            Ok(format!("sent your message to {}", recipient.display))
        });
        ctx.stage(action)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio_util::sync::CancellationToken;

    use super::contacts::Entry;
    use super::*;
    use crate::confirm::{ConfirmRegistry, Resolution};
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
                name: Some(to.to_owned()),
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
        let t = SendMessage::with_backend(Arc::new(Fake {
            sent: Arc::clone(&sent),
        }));
        (t, sent)
    }

    /// One conversation: a registry shared by all turns and a turn counter.
    struct Rig {
        reg: Arc<ConfirmRegistry>,
        turn: std::cell::Cell<u64>,
    }

    impl Rig {
        fn new() -> Self {
            Self {
                reg: Arc::new(ConfirmRegistry::new()),
                turn: std::cell::Cell::new(0),
            }
        }

        fn ctx(&self) -> ToolContext {
            self.turn.set(self.turn.get() + 1);
            let mut c = test_ctx(&std::env::temp_dir());
            c.user_turn = self.turn.get();
            c.confirm = Some(Arc::clone(&self.reg));
            c
        }

        async fn say(&self, said: &str, conf: Option<f32>) -> Resolution {
            // The whole question was heard.
            self.reg.hear_question();
            self.turn.set(self.turn.get() + 1);
            self.reg
                .resolve(self.turn.get(), said, conf, 0.6, &CancellationToken::new())
                .await
        }
    }

    fn found(people: Vec<Person>) -> Lookup {
        Lookup {
            total: people.len(),
            people,
        }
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
        Person {
            n: n.into(),
            o: String::new(),
            p,
            e,
        }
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
    fn phone_numbers_survive_odd_characters_and_extensions() {
        // No-break space, non-breaking hyphen, bidi marks around the number.
        assert_eq!(
            normalize_phone("\u{202A}+1\u{A0}(415)\u{A0}555\u{2011}0100\u{202C}").unwrap(),
            "+14155550100"
        );
        assert_eq!(
            normalize_phone("\u{200E}+84 912 345 678").unwrap(),
            "+84912345678"
        );
        // Extensions are cut.
        assert_eq!(
            normalize_phone("415-555-0100 ext. 22").unwrap(),
            "4155550100"
        );
        assert_eq!(normalize_phone("415-555-0100 x22").unwrap(), "4155550100");
        assert_eq!(normalize_phone("415-555-0100;22").unwrap(), "4155550100");
        // 6 to 15 digits.
        assert_eq!(normalize_phone("123456").unwrap(), "123456");
        assert_eq!(normalize_phone("12345"), None);
        assert_eq!(
            normalize_phone("+123456789012345").unwrap(),
            "+123456789012345"
        );
        assert_eq!(normalize_phone("+1234567890123456"), None);
        // Not a number: letters, a plus in the middle, nothing at all.
        assert_eq!(normalize_phone("call 4155550100"), None);
        assert_eq!(normalize_phone("415+5550100"), None);
        assert_eq!(normalize_phone(""), None);
        assert_eq!(normalize_phone("Max 4155550100"), None);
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
        let r = choose_recipient(&found(vec![ann.clone()]), "ann", Service::IMessage).unwrap();
        assert_eq!(r.handle, "+14155550100");
        assert_eq!(r.display, "Ann Lee (+14155550100)");
        assert_eq!(r.name.as_deref(), Some("Ann Lee"));

        let mail_only = person("Bob", vec![], vec![entry("", "bob@example.com")]);
        let r =
            choose_recipient(&found(vec![mail_only.clone()]), "bob", Service::IMessage).unwrap();
        assert_eq!(r.handle, "bob@example.com");
        assert!(choose_recipient(&found(vec![mail_only]), "bob", Service::Sms).is_err());

        // Several people: ask, unless exactly one's full or first name equals the query.
        let anna = person("Anna", vec![entry("", "5551234567")], vec![]);
        let err = choose_recipient(
            &found(vec![ann.clone(), anna.clone()]),
            "an",
            Service::IMessage,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("Ann Lee; Anna") && err.contains("which one"),
            "{err}"
        );
        let r = choose_recipient(&found(vec![ann, anna]), "anna", Service::IMessage).unwrap();
        assert_eq!(r.handle, "5551234567");

        let none = choose_recipient(&found(vec![]), "zed", Service::IMessage)
            .unwrap_err()
            .to_string();
        assert!(none.contains("no contact"));
    }

    #[test]
    fn a_first_name_alone_is_not_enough_when_two_people_share_it() {
        let a = person("Ann Lee", vec![entry("", "555 111 2222")], vec![]);
        let b = person("Ann Park", vec![entry("", "555 333 4444")], vec![]);
        let err = choose_recipient(&found(vec![a.clone(), b.clone()]), "Ann", Service::IMessage)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Ann Lee; Ann Park"), "{err}");
        // A full name picks one.
        let r = choose_recipient(&found(vec![a, b]), "ann park", Service::IMessage).unwrap();
        assert_eq!(r.handle, "5553334444");
        // A lone "Annabel" does match "ann" overall (single result) but a partial name among
        // several does not auto-pick.
        let x = person("Joanna", vec![entry("", "555 111 2222")], vec![]);
        let y = person("Hannah", vec![entry("", "555 333 4444")], vec![]);
        assert!(choose_recipient(&found(vec![x, y]), "ann", Service::IMessage).is_err());
    }

    #[test]
    fn a_truncated_lookup_is_refused() {
        let a = person("Ann Lee", vec![entry("", "555 111 2222")], vec![]);
        let lookup = Lookup {
            total: 12,
            people: vec![a],
        };
        let err = choose_recipient(&lookup, "Ann Lee", Service::IMessage)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("12 contacts match") && err.contains("fuller name"),
            "{err}"
        );
    }

    #[test]
    fn every_phone_is_tried_before_falling_back_to_email() {
        let p = person(
            "Cy",
            vec![
                entry("home", "ext 5"),
                entry("work", "415-555-0101"),
                entry("iPhone", "n/a"),
                entry("mobile", "+44 7700 900123"),
            ],
            vec![entry("", "cy@example.com")],
        );
        let r = choose_recipient(&found(vec![p]), "cy", Service::IMessage).unwrap();
        assert_eq!(r.handle, "+447700900123", "mobile first");
        let p = person(
            "Di",
            vec![entry("mobile", "garbage"), entry("home", "415-555-0102")],
            vec![],
        );
        let r = choose_recipient(&found(vec![p]), "di", Service::Sms).unwrap();
        assert_eq!(r.handle, "4155550102", "skips the unusable first phone");
        let p = person(
            "Ed",
            vec![entry("mobile", "garbage")],
            vec![entry("", "ed@example.com")],
        );
        let r = choose_recipient(&found(vec![p.clone()]), "ed", Service::IMessage).unwrap();
        assert_eq!(r.handle, "ed@example.com");
        assert!(choose_recipient(&found(vec![p]), "ed", Service::Sms).is_err());
    }

    #[tokio::test]
    async fn the_call_only_stages_and_the_question_is_built_by_code() {
        let (t, sent) = tool();
        let rig = Rig::new();
        let out = t
            .call(args("Ann", "running late"), &rig.ctx())
            .await
            .unwrap();
        assert!(
            out.starts_with("Staged for the user's confirmation:"),
            "{out}"
        );
        assert_eq!(
            rig.reg.question().unwrap(),
            "Emily needs your OK: Send “running late” to Ann (+14155550100). \
             Say yes to go ahead, or no."
        );
        assert_eq!(sent.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_yes_in_the_next_turn_sends_once() {
        let (t, sent) = tool();
        let rig = Rig::new();
        t.call(args("Ann", "hi"), &rig.ctx()).await.unwrap();
        match rig.say("yes", None).await {
            Resolution::Ran(text) => {
                assert_eq!(text, "Done: sent your message to Ann (+14155550100).")
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(sent.load(Ordering::SeqCst), 1);
        // Consumed.
        assert_eq!(rig.say("yes", None).await, Resolution::Idle);
        assert_eq!(sent.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn only_a_plain_yes_counts() {
        for said in ["no", "yes but change it", "send it to Bob", ""] {
            let (t, sent) = tool();
            let rig = Rig::new();
            t.call(args("Ann", "hi"), &rig.ctx()).await.unwrap();
            assert_eq!(rig.say(said, None).await, Resolution::Cancelled, "{said}");
            assert_eq!(sent.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn a_yes_after_an_intervening_turn_does_not_send() {
        let (t, sent) = tool();
        let rig = Rig::new();
        t.call(args("Ann", "hi"), &rig.ctx()).await.unwrap();
        assert_eq!(rig.say("no, don't", None).await, Resolution::Cancelled);
        assert_eq!(rig.say("yes", None).await, Resolution::Idle);
        assert_eq!(sent.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_poorly_heard_yes_is_not_accepted() {
        let (t, sent) = tool();
        let rig = Rig::new();
        t.call(args("Ann", "hi"), &rig.ctx()).await.unwrap();
        match rig.say("yes", Some(0.2)).await {
            Resolution::NotHeard(text) => {
                assert!(
                    text.contains("didn't catch that clearly") && text.contains("“hi”"),
                    "{text}"
                )
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(sent.load(Ordering::SeqCst), 0);
        assert!(matches!(
            rig.say("yes", Some(0.9)).await,
            Resolution::Ran(_)
        ));
        assert_eq!(sent.load(Ordering::SeqCst), 1);
        // Typed input has no confidence and always counts.
        t.call(args("Ann", "hi"), &rig.ctx()).await.unwrap();
        assert!(matches!(rig.say("yes", None).await, Resolution::Ran(_)));
        assert_eq!(sent.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn confirmation_expires() {
        let (t, sent) = tool();
        let rig = Rig::new();
        t.call(args("Ann", "hi"), &rig.ctx()).await.unwrap();
        rig.reg.hear_question();
        rig.reg
            .age(crate::tools::run_command::CONFIRMATION_TTL + Duration::from_secs(1));
        assert!(matches!(rig.say("yes", None).await, Resolution::Expired(_)));
        assert_eq!(sent.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn two_messages_in_one_round_are_one_batch_and_one_yes_sends_both() {
        let (t, sent) = tool();
        let rig = Rig::new();
        let c = rig.ctx();
        t.call(args("Ann", "one"), &c).await.unwrap();
        t.call(args("Bob", "two"), &c).await.unwrap();
        let q = rig.reg.question().unwrap();
        assert!(
            q.contains("1) Send “one” to Ann") && q.contains("2) Send “two” to Bob"),
            "{q}"
        );
        assert!(q.ends_with("Say yes to do both, or no."), "{q}");
        assert!(matches!(rig.say("yes", None).await, Resolution::Ran(_)));
        assert_eq!(sent.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_new_turn_replaces_the_staged_message() {
        let (t, sent) = tool();
        let rig = Rig::new();
        t.call(args("Ann", "old"), &rig.ctx()).await.unwrap();
        t.call(args("Bob", "new"), &rig.ctx()).await.unwrap();
        assert_eq!(rig.reg.descriptions().len(), 1);
        assert!(rig.reg.question().unwrap().contains("“new”"));
        let _ = rig.say("yes", None).await;
        assert_eq!(sent.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn arguments_are_validated() {
        let (t, sent) = tool();
        let rig = Rig::new();
        let c = rig.ctx();
        assert!(t.call(json!({"to": "Ann"}), &c).await.is_err());
        assert!(t.call(json!({"text": "hi"}), &c).await.is_err());
        assert!(
            t.call(json!({"to": "Ann", "text": "hi", "service": "fax"}), &c)
                .await
                .is_err()
        );
        let long = "x".repeat(MAX_TEXT_CHARS + 1);
        assert!(t.call(args("Ann", &long), &c).await.is_err());
        let medium = "x".repeat(MAX_STAGED_TEXT_CHARS + 1);
        let err = t.call(args("Ann", &medium), &c).await.unwrap_err();
        assert!(err.to_string().contains("read back"), "{err}");
        assert_eq!(rig.reg.question(), None);
        assert_eq!(sent.load(Ordering::SeqCst), 0);
        assert!(t.sensitive() && !t.untrusted());
    }

    #[tokio::test]
    async fn taint_never_blocks_staging_and_a_sub_agent_cannot_stage() {
        let (t, sent) = tool();
        let a = args("Ann", "hi");
        assert!(!t.sensitive_for(&a));
        let mut c = test_ctx(&std::env::temp_dir());
        c.confirm = None;
        assert!(t.call(a, &c).await.is_err());
        assert_eq!(sent.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn sms_is_said_in_the_question() {
        let (t, _) = tool();
        let rig = Rig::new();
        t.call(
            json!({"to": "Ann", "text": "hi", "service": "sms"}),
            &rig.ctx(),
        )
        .await
        .unwrap();
        assert!(rig.reg.question().unwrap().contains("“hi” by SMS to Ann"));
    }

    #[tokio::test]
    async fn trust_mode_never_sends_a_message_without_the_yes() {
        let (t, sent) = tool();
        let rig = Rig::new();
        let ctx = crate::testutil::with_trust(rig.ctx(), true);
        let out = t.call(args("Ann", "on my way"), &ctx).await.unwrap();
        assert!(
            out.starts_with("Staged for the user's confirmation:"),
            "{out}"
        );
        assert_eq!(sent.load(Ordering::SeqCst), 0);
        // No reason is added: this is not about outside content.
        assert!(!rig.reg.question().unwrap().contains("asking because"));
        assert!(matches!(rig.say("yes", None).await, Resolution::Ran(_)));
        assert_eq!(sent.load(Ordering::SeqCst), 1);
    }
}
