//! What Emily says: the opening, the prompt of each step, the lead into the next one, and the
//! fixed sentences a drill uses again and again.

use emily_plugin::Card;

use super::{Drill, DrillItem, Kind, Stage};
use crate::kana::rows;

/// The whole sentences a drill says again and again, each exactly as it is spoken (replies are
/// spoken a sentence at a time), so they can be made ready ahead. None has a kana, a number or
/// a name in it: only lines that never vary.
pub const FIXED_LINES: &[&str] = &[
    "Good.",
    "Nice.",
    "Yes, that's it.",
    "Well done.",
    "Right.",
    "Okay.",
    "Not quite.",
    "Say it.",
    "Try again.",
    "Once more?",
    "I'm not sure.",
    "I didn't catch that.",
    "I'm going by the reading I was given.",
    "Think what it means.",
    "Okay, we'll come back to it.",
    "Did you get it?",
    "That didn't sound like an answer.",
    "Read the one on the screen.",
    "Now without my help: read each one aloud.",
    "Now without my help: I say the English, you say the Japanese.",
    "Now without my help: I say the Japanese, you tell me what it means.",
    "Now with the card hidden: listen, then tell me what it means.",
    "Now fill in the blanks: say just the missing word.",
    "Just the missing word.",
    "Fill in the blank.",
    "What does it mean?",
    "I can't check repeats by ear, so I only listen.",
    "Now some new ones.",
    "A quick comparison.",
    "Once more for the ones you missed.",
    "Say okay to go on.",
    "Okay, skipping that one.",
    "Okay, counted as right.",
    "I'll listen more carefully for that one.",
    "I have nothing to take back.",
    "I'm not hearing the drill, so I'll pause it here.",
    "Tell me when you want to carry on.",
    "More, or stop here?",
    "Let's go over this set once more before moving on.",
];

/// The most characters of a memory aid the note for the model repeats.
const MAX_NOTE_HINT: usize = 120;

pub(super) const PRAISE: [&str; 5] = ["Good.", "Nice.", "Yes, that's it.", "Well done.", "Right."];

impl Drill {
    /// The first line, for the model to say when the drill starts, and the first card.
    pub fn opening(&self) -> (String, Card) {
        let asked: Vec<&DrillItem> = self.asked().collect();
        let fresh = asked.iter().filter(|i| i.fresh).count();
        let noun = match (asked.iter().all(|i| i.is_kana()), fresh) {
            (true, _) => "kana",
            (false, 1) => "word",
            (false, _) => "words",
        };
        let what = match (asked.len() - fresh, fresh) {
            (0, n) => format!("{n} new {noun} today."),
            (n, 0) => format!("{n} to review today."),
            (r, n) => format!("{r} to review and {n} new {noun} today."),
        };
        let first = match self.stage() {
            Stage::Repeat => format!("Repeat after me: 「{}」.", self.said(self.current())),
            _ => self.prompt(),
        };
        // A reading nothing confirmed is said so once, before the first item.
        let doubt = if self.unverified.is_empty() {
            ""
        } else {
            " I'm going by the reading I was given."
        };
        (format!("{what}{doubt} {first}"), self.card(None))
    }

    /// One short line for the model about where the drill is. The stable rules (what to do
    /// with a question, when to stop) are in the teaching rules, not here.
    pub fn note(&self) -> String {
        // What a recall asks is named when it is not the plain reading of kana.
        let asks = match self.current().kind {
            Kind::Read => String::new(),
            kind => format!(" ({})", kind.spec().name),
        };
        let stage = match self.stage() {
            Stage::Meet => "meet a new kana".to_owned(),
            Stage::Repeat => "repeat after me".to_owned(),
            Stage::Recall => format!("recall{asks}"),
            Stage::Retry => format!("recall{asks} again (missed earlier)"),
            Stage::Note => "hear a note (not graded; any reply moves on)".to_owned(),
            Stage::Contrast => "compare two kana or words side by side".to_owned(),
        };
        let item = self.current();
        let label = if item.is_kana() {
            "Shape hint"
        } else {
            "Memory aid"
        };
        let shape = item.hint.as_ref().map_or(String::new(), |hint| {
            let hint: String = hint.chars().take(MAX_NOTE_HINT).collect();
            format!(" {label} for 「{}」: \"{hint}\".", item.written())
        });
        format!(
            "A drill runs by itself: step {} of {}, 「{}」, {stage}.{shape} Prompt: {} \
             The drill grades and counts: never score attempts yourself.",
            self.at.min(self.steps.len() - 1) + 1,
            self.steps.len(),
            self.said(item),
            self.prompt()
        )
    }

    /// What to say, and show, when a saved drill is picked up again.
    pub fn resume_opening(&self) -> (String, Card) {
        let line = format!(
            "We were on 「{}」. {}",
            self.said(self.current()),
            self.prompt()
        );
        (line, self.card(None))
    }

    /// The prompt for the current item.
    pub fn prompt(&self) -> String {
        let item = self.current();
        match self.stage() {
            Stage::Note => format!("{} Say okay to go on.", self.note_text(item).0),
            Stage::Contrast => match self.partner() {
                Some(other) => format!(
                    "This is 「{}」, this is 「{}」. Say 「{}」.",
                    self.said(other),
                    self.said(item),
                    self.said(item)
                ),
                None => format!("Say 「{}」.", self.said(item)),
            },
            Stage::Meet => meet_speech("New one", item, self.twin_known(item)),
            Stage::Repeat => format!("Say 「{}」.", self.said(item)),
            Stage::Recall | Stage::Retry => item
                .kind
                .prompt(&item.kana, item.meaning.as_deref().unwrap_or(&item.romaji)),
        }
    }

    /// The note of `item`: what is said, and the short line for the card. A kanji's note is its
    /// own; a dakuten group's is the rule that goes with its kana.
    pub(super) fn note_text(&self, item: &DrillItem) -> (String, String) {
        match &item.note {
            Some(note) => (note.spoken.clone(), note.card.clone()),
            None => rows::rule_for(&item.key).unwrap_or_default(),
        }
    }

    /// What is said when the answer is shown: the sound to copy, or the meaning.
    pub(super) fn reveal_line(&self, item: &DrillItem) -> String {
        format!("{} Say it.", self.answer_line(item))
    }

    /// The answer of `item` as a sentence: its sound (a cloze's word, then the whole sentence),
    /// or its meaning.
    pub(super) fn answer_line(&self, item: &DrillItem) -> String {
        match (item.kind.spec().in_english, item.meaning.as_deref()) {
            (true, Some(meaning)) => format!("It means \"{meaning}\"."),
            _ => match &item.blank {
                Some(blank) => format!("It's 「{}」: 「{}」.", blank.fill.kana, self.said(item)),
                None => format!("It's 「{}」.", self.said(item)),
            },
        }
    }

    /// Whether the step before this one asked the same kind of question.
    fn same_kind_as_before(&self) -> bool {
        self.at
            .checked_sub(1)
            .and_then(|before| self.steps.get(before))
            .is_none_or(|(item, _)| self.items[*item].kind == self.current().kind)
    }

    /// What to say to start the current step, coming from a step at stage `prev`.
    pub(super) fn transition(&self, prev: Stage) -> String {
        match self.stage() {
            Stage::Note => self.prompt(),
            Stage::Contrast => format!("A quick comparison. {}", self.prompt()),
            Stage::Meet => {
                let first = !self.steps[..self.at].iter().any(|s| s.1 == Stage::Meet);
                if first && prev != Stage::Note {
                    format!(
                        "Now some new ones. {}",
                        meet_speech("New one", self.current(), self.twin_known(self.current()))
                    )
                } else {
                    meet_speech(
                        "Next new one",
                        self.current(),
                        self.twin_known(self.current()),
                    )
                }
            }
            Stage::Repeat if prev == Stage::Recall => format!(
                "Next few. Repeat after me: 「{}」.",
                self.said(self.current())
            ),
            Stage::Repeat if prev == Stage::Note => {
                format!("Repeat after me: 「{}」.", self.said(self.current()))
            }
            Stage::Repeat => format!("Next: 「{}」.", self.said(self.current())),
            Stage::Retry if prev != Stage::Retry => {
                format!("Once more for the ones you missed. {}", self.prompt())
            }
            Stage::Retry => self.prompt(),
            // The same kind carries on; a new kind of question is introduced.
            Stage::Recall if prev == Stage::Recall && self.same_kind_as_before() => self.prompt(),
            Stage::Recall => format!("{} {}", self.current().kind.spec().lead_in, self.prompt()),
        }
    }
}

/// `New one: 「た」. Looks like the letters t and a. Say 「た」.` (`intro` starts it).
pub(super) fn meet_speech(intro: &str, item: &DrillItem, twin_known: bool) -> String {
    if let Some((base, circle)) = rows::plain_of(&item.text) {
        let marks = if circle { "the circle" } else { "the marks" };
        let note = rows::special_note(&item.text, twin_known)
            .map_or_else(String::new, |n| format!(" {n}"));
        return format!(
            "「{base}」 with {marks} is 「{}」.{note} Say 「{}」.",
            item.text, item.text
        );
    }
    let mut speech = format!("{intro}: 「{}」.", item.text);
    if let Some(hint) = &item.hint {
        let hint = hint.trim().trim_end_matches('.');
        let mut chars = hint.chars();
        if let Some(first) = chars.next() {
            let hint: String = first.to_uppercase().chain(chars).collect();
            speech.push_str(&format!(" {}.", quote_kana(&hint)));
        }
    }
    speech.push_str(&format!(" Say 「{}」.", item.text));
    speech
}

/// `text` with each run of kana put in 「」, so it is spoken by the Japanese voice ("like き with
/// one line fewer").
pub(super) fn quote_kana(text: &str) -> String {
    let is_kana = |c: char| ('\u{3040}'..='\u{30FF}').contains(&c);
    let mut out = String::new();
    let mut open = false;
    for c in text.chars() {
        if is_kana(c) != open {
            out.push(if open { '」' } else { '「' });
            open = !open;
        }
        out.push(c);
    }
    if open {
        out.push('」');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kana_in_a_spoken_hint_is_quoted() {
        assert_eq!(
            quote_kana("Like き with one line fewer"),
            "Like 「き」 with one line fewer"
        );
        assert_eq!(quote_kana("Like ね and わ"), "Like 「ね」 and 「わ」");
        assert_eq!(quote_kana("Two eels"), "Two eels");
    }
}
