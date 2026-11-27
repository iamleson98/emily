//! `send_message`: send an iMessage or SMS with the Messages app, only after the user agreed.
//!
//! Same flow as `run_command`'s confirmation: the first call resolves the recipient to a
//! concrete phone number or email, stores `{recipient, text}` as pending and tells the model to
//! read it back and ask. A later call executes only when the raw text of that later user turn
//! is an affirmation ([`is_affirmation`]) and recipient and text are identical to the pending
//! ones, within [`CONFIRMATION_TTL`]. The check is made in code against
//! [`ToolContext::user_text`], so the model cannot confirm for the user.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::super::osa::{self, Lang};
use super::clip;
use super::contacts::{self, Lookup, Person};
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

/// A message waiting for the user's yes.
struct Pending {
    handle: String,
    text: String,
    service: Service,
    created: Instant,
    /// The user turn that created it (or last asked again): the confirmation must come from the
    /// very next one.
    turn: u64,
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
    /// A confirmation is consumed when used. It must come from the very next user turn: a
    /// pending message that any other turn went by is dropped and treated as a fresh request.
    fn take_confirmation(
        &self,
        handle: &str,
        text: &str,
        service: Service,
        ctx: &ToolContext,
    ) -> Confirmation {
        let mut pending = self.pending();
        if let Some(p) = pending.as_mut()
            && p.handle == handle
            && p.text == text
            && p.service == service
            && p.created.elapsed() < CONFIRMATION_TTL
            && ctx.user_turn == p.turn.wrapping_add(1)
            && is_affirmation(&ctx.user_text)
        {
            if ctx.heard_clearly() {
                *pending = None;
                return Confirmation::Confirmed;
            }
            // Keep it, and let the answer to the repeated question count as the next turn.
            p.turn = ctx.user_turn;
            return Confirmation::NotHeard;
        }
        *pending = Some(Pending {
            handle: handle.to_owned(),
            text: text.to_owned(),
            service,
            created: Instant::now(),
            turn: ctx.user_turn,
        });
        Confirmation::Needed
    }
}

/// What [`SendMessage::take_confirmation`] decided.
enum Confirmation {
    /// The user said yes in the very next turn: send it.
    Confirmed,
    /// Not confirmed; the message is now pending (ask the user).
    Needed,
    /// A yes that the speech recogniser was not sure about; the message stays pending.
    NotHeard,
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

    /// Never blocked by the untrusted-content guard. The staging call only reads the message
    /// back to the user, and the call that sends needs the user's own clear yes, checked in code
    /// ([`SendMessage::take_confirmation`]), to exactly the text that was read back, so
    /// tainted content cannot send anything by itself. Blocking either call would only make
    /// the user confirm a second time after reading their messages.
    fn sensitive_for(&self, _input: &Value) -> bool {
        false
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
        match self.take_confirmation(&recipient.handle, text, service, ctx) {
            Confirmation::Confirmed => {}
            Confirmation::NotHeard => {
                return Ok(format!(
                    "NEEDS_CONFIRMATION: I did not hear a clear yes (the speech recogniser was \
                     not sure what was said). The message to {} has NOT been sent. Ask the user \
                     to say it again, in one short sentence, then wait. If they clearly agree, \
                     call send_message again in their next message with exactly the same `to` \
                     and `text`.",
                    recipient.display
                ));
            }
            Confirmation::Needed => {
                let who = match &recipient.name {
                    Some(name) => format!(
                        "Resolved contact: \"{name}\", handle {}. Read the full name \"{name}\" \
                         back to the user exactly as written, so they can catch a wrong person",
                        recipient.handle
                    ),
                    None => format!(
                        "Recipient: {} (a number or address the user gave, not a contact)",
                        recipient.handle
                    ),
                };
                return Ok(format!(
                    "NEEDS_CONFIRMATION: Read the message and recipient back to the user and ask \
                     if you should send it. Do not send until they say yes in their next \
                     message. {who}. Message: \"{text}\". If they agree, call send_message \
                     again in their next message with exactly the same `to` and `text`."
                ));
            }
        }
        tracing::info!(recipient = %recipient.handle, "send_message sending");
        self.backend.send(&recipient, text, service).await?;
        Ok(format!("Sent to {}.", recipient.display))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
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
        let t = SendMessage::with_backend(Box::new(Fake {
            sent: Arc::clone(&sent),
        }));
        (t, sent)
    }

    thread_local! {
        static TURN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }

    /// A context for the next user turn of this test (each call is a new turn).
    fn ctx(said: &str) -> ToolContext {
        let turn = TURN.with(|t| {
            t.set(t.get() + 1);
            t.get()
        });
        ctx_turn(said, turn, None)
    }

    fn ctx_turn(said: &str, turn: u64, confidence: Option<f32>) -> ToolContext {
        let mut c = test_ctx(&std::env::temp_dir());
        c.user_text = Arc::from(said);
        c.user_turn = turn;
        c.stt_confidence = confidence;
        c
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
        assert!(
            out.contains("\"Ann\"") && out.contains("exactly as written"),
            "the resolved full name is to be read back: {out}"
        );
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
    async fn a_yes_after_an_intervening_turn_does_not_send() {
        let (t, sent) = tool();
        t.call(args("Ann", "hi"), &ctx_turn("message Ann hi", 10, None))
            .await
            .unwrap();
        // "No, don't" in between; the model may call the tool again or not.
        let out = t
            .call(args("Ann", "hi"), &ctx_turn("no, don't", 11, None))
            .await
            .unwrap();
        assert!(out.starts_with("NEEDS_CONFIRMATION"), "{out}");
        // A turn went by since the question: this yes is not an answer to it.
        let out = t
            .call(args("Ann", "hi"), &ctx_turn("yes", 13, None))
            .await
            .unwrap();
        assert!(out.starts_with("NEEDS_CONFIRMATION"), "{out}");
        assert_eq!(sent.load(Ordering::SeqCst), 0);
        // The very next turn after a fresh question does confirm.
        let out = t
            .call(args("Ann", "hi"), &ctx_turn("yes", 14, None))
            .await
            .unwrap();
        assert!(out.starts_with("Sent to"), "{out}");
    }

    #[tokio::test]
    async fn a_poorly_heard_yes_is_not_accepted() {
        let (t, sent) = tool();
        t.call(args("Ann", "hi"), &ctx_turn("message Ann hi", 1, Some(0.9)))
            .await
            .unwrap();
        let out = t
            .call(args("Ann", "hi"), &ctx_turn("yes", 2, Some(0.2)))
            .await
            .unwrap();
        assert!(out.contains("did not hear a clear yes"), "{out}");
        assert_eq!(sent.load(Ordering::SeqCst), 0);
        // Asked again, a clear yes in the next turn sends.
        let out = t
            .call(args("Ann", "hi"), &ctx_turn("yes", 3, Some(0.9)))
            .await
            .unwrap();
        assert!(out.starts_with("Sent to"), "{out}");
        assert_eq!(sent.load(Ordering::SeqCst), 1);
        // Typed input has no confidence and always counts.
        t.call(args("Ann", "hi"), &ctx_turn("again", 4, None))
            .await
            .unwrap();
        let out = t
            .call(args("Ann", "hi"), &ctx_turn("yes", 5, None))
            .await
            .unwrap();
        assert!(out.starts_with("Sent to"), "{out}");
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

    #[tokio::test]
    async fn taint_never_blocks_staging_or_the_confirmed_send() {
        let (t, sent) = tool();
        let a = args("Ann", "hi");
        assert!(!t.sensitive_for(&a));
        t.call(a.clone(), &ctx("reply to Ann")).await.unwrap();
        assert!(!t.sensitive_for(&a));
        // Without the user's own yes the code still refuses to send.
        let out = t.call(a.clone(), &ctx("what time is it")).await.unwrap();
        assert!(out.starts_with("NEEDS_CONFIRMATION"));
        assert_eq!(sent.load(Ordering::SeqCst), 0);
        t.call(a, &ctx("yes")).await.unwrap();
        assert_eq!(sent.load(Ordering::SeqCst), 1);
    }
}
