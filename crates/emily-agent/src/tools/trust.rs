//! Trust mode (`agent.trust`): do what the user says without asking first.
//!
//! With trust on, the tools that would *stage* an action (commands, file changes, switching the
//! project folder, ordinary clicks and typing) run it at once instead ([`ToolContext::stage_or_run`]).
//! Trust never reaches further than that:
//!
//! - what the tools refuse stays refused (denied commands, protected places, password fields,
//!   blocked apps);
//! - sending messages to other people and paying or buying still ask (those words are kept in
//!   [`send_or_pay_word`]);
//! - a turn that has read content from outside the user's control (a web page, mail, a message,
//!   text on the screen, a file outside the workspace) still asks, because that content may have
//!   steered the model. The question says why ([`Trust::Tainted`]).

use super::ToolContext;

/// What trust mode means for the call that is being made right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trust {
    /// Trust mode is off (or this context cannot ask anything): behave as without it.
    Off,
    /// Trust mode is on and nothing from outside was read this turn: run at once.
    On,
    /// Trust mode is on, but the turn read outside content: ask, and say why. Holds the short
    /// reason clause, such as "I just read a web page".
    Tainted(String),
}

impl ToolContext {
    /// Trust mode for a call made now. Only the content read in *this* user turn counts: what
    /// came earlier is no longer steering the model once the user has spoken again.
    pub fn trust(&self) -> Trust {
        if !self.config.agent.trust || self.confirm.is_none() {
            return Trust::Off;
        }
        let sources: Vec<String> = self
            .taint
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|s| !is_own_work(s))
            .cloned()
            .collect();
        match sources.as_slice() {
            [] => Trust::On,
            some => Trust::Tainted(taint_reason(some)),
        }
    }

    /// `description` with the reason for asking added, when trust mode is on and the turn read
    /// outside content: `Run: ls (asking because I just read a web page)`.
    pub fn with_trust_reason(&self, description: &str) -> String {
        match self.trust() {
            Trust::Tainted(reason) => add_reason(description, &reason),
            _ => description.to_owned(),
        }
    }

    /// Run `action` now when trust mode allows it; otherwise stage it for the user's yes (with
    /// the reason, when the only thing in the way is outside content read this turn). Returns
    /// the text for the model.
    pub async fn stage_or_run(
        &self,
        mut action: crate::confirm::PendingAction,
    ) -> Result<String, crate::error::AgentError> {
        match self.trust() {
            Trust::On => {
                let done = action.run_now(self.cancel.clone()).await?;
                Ok(format!("Done: {}.", done.trim().trim_end_matches('.')))
            }
            Trust::Tainted(reason) => {
                action.description = add_reason(&action.description, &reason);
                self.stage(action)
            }
            Trust::Off => self.stage(action),
        }
    }
}

/// `text (asking because <reason>)`.
pub(crate) fn add_reason(text: &str, reason: &str) -> String {
    format!("{} (asking because {reason})", text.trim_end())
}

/// A short, speakable reason for asking, from the tools whose output was read this turn.
/// Tools whose output is the user's own work (their files and their commands' output). In trust
/// mode they do not make Emily ask: building, then running the tests, then fixing a file is one
/// normal turn. Content from outside (web pages, mail, messages, the screen, the clipboard) still
/// does, because a stranger may have written it.
pub(crate) fn is_own_work(tool: &str) -> bool {
    matches!(
        tool,
        "run_command"
            | "read_file"
            | "read_pdf"
            | "list_files"
            | "search_files"
            | "find_files"
            | "coding_agent"
    )
}

pub(crate) fn taint_reason(sources: &[String]) -> String {
    let first = sources.first().map_or("", String::as_str);
    let what = if first.contains("web") || first.contains("fetch") || first.contains("search") {
        "a web page"
    } else if first.contains("mail") {
        "an email"
    } else if first.contains("message") {
        "a message"
    } else if first.contains("ui_") || first.contains("screen") {
        "text on your screen"
    } else if first.contains("clipboard") {
        "your clipboard"
    } else if first.contains("file") || first.contains("list") || first.contains("read") {
        "a file from outside my workspace"
    } else if first == "run_command" {
        "command output"
    } else {
        "something from outside"
    };
    format!("I just read {what}")
}

/// Words that mean sending something to other people, paying, buying or closing an account.
/// Trust mode keeps asking for an action with one of these in its target, menu path or default
/// button. Whole words, ignoring case.
const SEND_PAY_WORDS: &[&str] = &[
    "send",
    "submit",
    "post",
    "publish",
    "share",
    "reply",
    "forward",
    "tweet",
    "buy",
    "purchase",
    "pay",
    "order",
    "checkout",
    "transfer",
    "donate",
    "subscribe",
    "invoice",
];

/// Phrases for the same (a word alone would be too wide, or too narrow).
const SEND_PAY_PHRASES: &[&str] = &[
    "place order",
    "delete account",
    "close account",
    "remove account",
    "cancel subscription",
    "check out",
    "pay now",
    "buy now",
    "apple pay",
];

/// The send, pay or buy word in a label, menu path or button name, if any.
pub(crate) fn send_or_pay_word(text: &str) -> Option<String> {
    let lowered: String = text
        .chars()
        .filter(|c| !matches!(c, '\'' | '’' | '‘'))
        .flat_map(char::to_lowercase)
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    let words: Vec<&str> = lowered.split_whitespace().collect();
    for pair in words.windows(2) {
        let p = format!("{} {}", pair[0], pair[1]);
        if SEND_PAY_PHRASES.contains(&p.as_str()) {
            return Some(p);
        }
    }
    words.iter().find_map(|w| {
        let base = w.strip_suffix('s').unwrap_or(w);
        SEND_PAY_WORDS
            .iter()
            .find(|r| **r == *w || **r == base)
            .map(|r| (*r).to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_and_pay_words_are_found_as_whole_words() {
        for yes in [
            "Send",
            "Send Message",
            "Reply All",
            "Place Order",
            "Pay now",
            "Buy",
            "File > Share",
            "Delete Account",
            "Purchases",
            "Post",
        ] {
            assert!(send_or_pay_word(yes).is_some(), "{yes}");
        }
        for no in [
            "Save",
            "Build",
            "Run tests",
            "Delete",
            "OK",
            "Open",
            "Sender list",
            "Postal code",
        ] {
            assert_eq!(send_or_pay_word(no), None, "{no}");
        }
    }

    #[test]
    fn the_reason_names_what_was_read() {
        assert_eq!(
            taint_reason(&["fetch_url".into()]),
            "I just read a web page"
        );
        assert_eq!(
            taint_reason(&["web_search".into()]),
            "I just read a web page"
        );
        assert_eq!(taint_reason(&["mail_read".into()]), "I just read an email");
        assert_eq!(
            taint_reason(&["ui_look".into()]),
            "I just read text on your screen"
        );
        assert_eq!(
            add_reason("Run: ls ", "I just read a web page"),
            "Run: ls (asking because I just read a web page)"
        );
    }

    #[test]
    fn own_work_does_not_count_as_outside_content() {
        for t in [
            "run_command",
            "read_file",
            "read_pdf",
            "search_files",
            "find_files",
            "list_files",
        ] {
            assert!(is_own_work(t), "{t}");
        }
        for t in [
            "fetch_url",
            "web_search",
            "messages_read",
            "screen_read",
            "clipboard_read",
        ] {
            assert!(!is_own_work(t), "{t}");
        }
    }
}
