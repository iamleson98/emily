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
//!   text on the screen, the clipboard) still asks about everything sensitive. The question says
//!   why ([`Trust::Tainted`]).
//!
//! Where a tool's content comes from is the tool's own statement ([`Tool::source`], see
//! [`Source`]), and [`ToolContext::taint_source_of`] is the one place that turns it into a
//! decision, for the tool loop and for [`ToolContext::trust`] alike:
//!
//! - a read inside the workspace is the user's own and never taints (the tool says so in
//!   `untrusted_for`);
//! - the output of the user's own commands does not taint in trust mode: building, then running
//!   the tests, then fixing a file is one normal turn;
//! - a read of the user's own files *outside* the workspace (a download may carry text that
//!   addresses the model) does taint, but in trust mode the turn may still do what stays inside
//!   the workspace: a call whose tool says [`Tool::stays_in_workspace`] (writing or editing a
//!   workspace file, making a PDF or folder there, `deep_work`, whose sub-agent has no shell)
//!   runs without asking. Commands, messages, screen actions and anything outside the workspace
//!   ask.
//!
//! With trust off every untrusted result is [`Source::Outside`], except that private text (the
//! user's files outside the workspace, the clipboard, the screen) stays [`Source::Private`]: it
//! taints exactly as much, and the egress guard still needs to know it was read.

use super::{Tool, ToolContext};

/// Whose content an untrusted tool result is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Source {
    /// Someone else's: web pages, mail, messages, the screen, the clipboard, third-party servers.
    #[default]
    Outside,
    /// The user's own files, read from outside the workspace.
    UserFiles,
    /// The output of a command the user asked for.
    UserCommands,
    /// Private text from the user's own machine that others may have written into too: the
    /// clipboard, text on the screen, notes, messages, the calendar. Taints like
    /// [`Source::Outside`], and counts for the egress guard (see [`Source::is_private`]).
    Private,
}

/// How far a result taints the rest of the turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Taint {
    /// Not at all.
    Clean,
    /// Sensitive tools are blocked, except calls that stay inside the workspace.
    UserFiles,
    /// Every sensitive tool is blocked.
    Outside,
}

impl Source {
    /// How much a result of this source taints the turn.
    pub fn taint(self) -> Taint {
        match self {
            Source::Outside | Source::Private => Taint::Outside,
            Source::UserFiles => Taint::UserFiles,
            Source::UserCommands => Taint::Clean,
        }
    }

    /// Whether the text read is the user's private text, which the egress guard keeps from
    /// being sent to the network unasked: the user's files outside the workspace, and
    /// [`Source::Private`] reads.
    pub fn is_private(self) -> bool {
        matches!(self, Source::UserFiles | Source::Private)
    }
}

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
    /// Whether trust mode is in effect: on in the config, and a user who can be asked.
    pub(crate) fn trust_active(&self) -> bool {
        self.config.agent.trust && self.confirm.is_some()
    }

    /// Whose content the result of this call is, when it is untrusted at all (`None`: it is the
    /// user's own workspace, or the tool does not read anything). The only place that decides.
    pub fn taint_source_of(&self, tool: &dyn Tool, input: &serde_json::Value) -> Option<Source> {
        tool.untrusted_for(input)
            .then(|| match tool.source_for(input) {
                source if self.trust_active() => source,
                source if source.is_private() => Source::Private,
                _ => Source::Outside,
            })
    }

    /// Trust mode for a call made now. Only the content read in *this* user turn counts: what
    /// came earlier is no longer steering the model once the user has spoken again.
    pub fn trust(&self) -> Trust {
        if !self.trust_active() {
            return Trust::Off;
        }
        let sources: Vec<String> = self
            .taint
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(_, source)| source.taint() > Taint::Clean)
            .map(|(name, _)| name.clone())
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
pub(crate) fn taint_reason(sources: &[String]) -> String {
    let first = sources.first().map_or("", String::as_str);
    let what = if first.contains("web")
        || first.contains("fetch")
        || first.contains("search")
        || first == "browser"
    {
        "a web page"
    } else if first.contains("mail") {
        "an email"
    } else if first.contains("message") {
        "a message"
    } else if first.contains("ui_") || first.contains("screen") {
        "text on your screen"
    } else if first.contains("clipboard") {
        "your clipboard"
    } else if first.contains("note") {
        "your notes"
    } else if first.contains("calendar") || first.contains("reminder") {
        "your calendar or reminders"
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

    /// A reader whose `untrusted_for` says whether `{"outside": true}`.
    struct Reader(Source);
    #[async_trait::async_trait]
    impl Tool for Reader {
        fn spec(&self) -> emily_llm::ToolSpec {
            emily_llm::ToolSpec {
                name: "reader".into(),
                description: "reader".into(),
                input_schema: serde_json::json!({"type": "object"}),
            }
        }
        fn untrusted_for(&self, input: &serde_json::Value) -> bool {
            input["outside"].as_bool().unwrap_or(false)
        }
        fn source(&self) -> Source {
            self.0
        }
        async fn call(
            &self,
            _: serde_json::Value,
            _: &ToolContext,
        ) -> Result<String, crate::error::AgentError> {
            Ok(String::new())
        }
    }

    fn ctx(trust: bool, confirm: bool) -> ToolContext {
        let mut ctx = crate::testutil::with_trust(
            crate::testutil::test_ctx(std::path::Path::new(".")),
            trust,
        );
        if !confirm {
            ctx.confirm = None;
        }
        ctx
    }

    #[test]
    fn only_a_read_that_leaves_the_workspace_taints_and_trust_decides_whose_it_is() {
        use serde_json::json;
        let files = Reader(Source::UserFiles);
        let on = ctx(true, true);
        // Inside the workspace: the user's own, never taints.
        assert_eq!(on.taint_source_of(&files, &json!({"outside": false})), None);
        // Outside it: taints, as the user's own file in trust mode, as private text (tainting
        // as far as outside content) without.
        let outside = json!({"outside": true});
        assert_eq!(
            on.taint_source_of(&files, &outside),
            Some(Source::UserFiles)
        );
        assert_eq!(
            ctx(false, true).taint_source_of(&files, &outside),
            Some(Source::Private)
        );
        // No user to ask (a sub-agent): trust is not in effect either.
        assert_eq!(
            ctx(true, false).taint_source_of(&files, &outside),
            Some(Source::Private)
        );
        // Private text (the clipboard, the screen) stays private in both modes.
        let private = Reader(Source::Private);
        for c in [&on, &ctx(false, true)] {
            assert_eq!(c.taint_source_of(&private, &outside), Some(Source::Private));
        }
        assert_eq!(
            on.taint_source_of(&Reader(Source::Outside), &outside),
            Some(Source::Outside)
        );
    }

    #[test]
    fn trust_asks_after_an_outside_file_or_outside_content_but_not_after_the_users_commands() {
        let c = ctx(true, true);
        assert_eq!(c.trust(), Trust::On);
        c.note_taint_from("run_command", Source::UserCommands);
        assert_eq!(c.trust(), Trust::On);
        c.note_taint_from("read_doc", Source::UserFiles);
        assert_eq!(
            c.trust(),
            Trust::Tainted("I just read a file from outside my workspace".into())
        );
        assert_eq!(ctx(false, true).trust(), Trust::Off);
    }

    #[test]
    fn private_sources_taint_like_outside_content_and_count_for_the_egress_guard() {
        assert_eq!(Source::Private.taint(), Source::Outside.taint());
        assert!(Source::Private.is_private() && Source::UserFiles.is_private());
        assert!(!Source::Outside.is_private() && !Source::UserCommands.is_private());
        let c = ctx(true, true);
        assert!(!c.private_read());
        c.note_taint_from("web", Source::Outside);
        assert!(!c.private_read());
        c.note_taint_from("clipboard_read", Source::Private);
        assert!(c.private_read());
        assert_eq!(c.private_names(), ["clipboard_read"]);
        let mut earlier = ctx(true, true);
        earlier.prior_private = true;
        assert!(earlier.private_read());
    }

    #[test]
    fn sources_rank_by_how_far_they_taint() {
        assert_eq!(Source::UserCommands.taint(), Taint::Clean);
        assert!(Source::UserFiles.taint() < Source::Outside.taint());
        assert!(Taint::Clean < Taint::UserFiles);
    }

    #[test]
    fn the_real_tools_declare_their_source_and_reach() {
        use serde_json::json;
        let inside = json!({"path": "notes.txt"});
        let outside = json!({"path": "~/Downloads/x.txt"});
        let tools = crate::tools::file_ops::conversation_tools_with(
            crate::tools::file_ops::FileEnv::from_env(),
            Default::default(),
        );
        assert!(!tools.is_empty(), "no home folder in this environment");
        for tool in &tools {
            let name = tool.spec().name;
            match name.as_str() {
                "read_file" | "list_files" | "read_doc" | "search_files" | "find_files" => {
                    assert_eq!(tool.source(), Source::UserFiles, "{name}")
                }
                "write_file" | "edit_file" | "make_folder" | "make_pdf" | "make_docx"
                | "make_xlsx" => {
                    assert!(tool.stays_in_workspace(&inside), "{name}");
                    assert!(!tool.stays_in_workspace(&outside), "{name}");
                }
                "delete_file" | "move_file" | "open_file" => {
                    assert!(!tool.stays_in_workspace(&inside), "{name}")
                }
                _ => {}
            }
        }
    }
}
