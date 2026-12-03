//! The one tool the model uses to run a Japanese lesson: `japanese`.
//!
//! One tool keeps a single schema in the cached prompt. The long instructions come back once, as
//! the result of `start`, and so live in the conversation history instead of every request.

use std::sync::Arc;

use async_trait::async_trait;
use emily_agent::{AgentError, Tool, ToolContext};
use emily_llm::ToolSpec;
use emily_plugin::{Card, Segment, Tone};
use serde_json::{Value, json};

use crate::curriculum::Item;
use crate::curriculum::cards::Dealt;
use crate::items::parse;
use crate::kana::hints;
use crate::kana::rows::{self, ROW_NAMES, Script};
use crate::profile::KnownKana;
use crate::reading::{self, Reading};
use crate::romaji;
use crate::session::{Focus, Shared, Shown};

/// The rules for the model, returned by `start` (sent once per practice session).
pub const TEACHING_RULES: &str = "\
Teaching rules:
1. You are a patient tutor for an adult complete beginner. Speak English, one or two short sentences per reply.
2. Write all Japanese in 「」, never romaji, so the Japanese voice says it.
3. Never teach or quiz kana by hand. To teach a row or a rule (like dakuten), call japanese start focus=kana row=... (vowels, k, s, t, n, h, m, y, r, w, n-solo, dakuten-k, dakuten-s, dakuten-t, dakuten-h, dakuten, handakuten, yoon). Katakana has the same rows: add script=katakana (plus row long, the ー mark). The drill grades by listening.
4. Never describe a shape unless a tool result gave you the hint; then use that hint.
5. Never list more than one pair or item in a reply, and never give a table. Call japanese show for every item you name. While a drill runs, show leaves it running and only returns the item's reading: answer briefly, then say the prompt the result gives.
6. Follow the learner's lead. When they ask for something else, switch at once (stop_drill, or start the new thing) and do not go back to the old plan in the middle of the lesson; offer it once, at the end.
7. A beginner who cannot read kana learns kana before words or phrases.
8. While a drill runs you only get the turns that are not attempts. Answer briefly; a note step is only listened to, not graded, and a side-by-side step is practice, not a test. Always end with the drill's prompt. Never score, count or praise attempts yourself, and never call result: the drill does. When a set ends and they want more, call japanese start or drill; do not invent exercises.
9. The transcript of short Japanese is unreliable (\"Okay.\", \"Sir.\"). Judge an attempt only from the recogniser note, never from the transcript; if there is no recogniser note twice in a row, judge kindly from the transcript and move on.
10. You plan words, phrases, kanji and grammar; the plugin runs and grades them. From the learner line pick 3 to 6 new items they can read and call japanese drill cards=[...]. When something is due, offer japanese start focus=review first: it needs no words from you.
11. A card is {t, r, en, k, hint, tag}. t: the text. r: its reading in kana (checked, and replaced if wrong). en: the meaning, more accepted answers after | (\"eat|to eat\"). k: read, say or mean (say with en, else read). hint: a memory aid. tag: the topic (N5, grammar:は). For focus=kanji a card is a kanji with en and ex, its words as \"食べる|to eat\": N5 first, then N4. Tell the learner briefly when a reading was replaced or a card left out.
12. Without the pronunciation model the drill has the learner say whether they got each answer, so use drill as usual; call japanese result only then, for a kana or an item already taught, when the note says it was right. Explain grammar only when asked, briefly, with one example. When they want to stop, call japanese stop and give a one-sentence summary.";

/// What `start` says instead of the rules once they were sent in this conversation.
const RULES_SENT: &str = "Teaching rules: as sent earlier in this conversation.";

/// The rules, or a pointer to them when they went out recently in this conversation. Old long
/// tool results are shortened in the agent's history, so they are sent again every few turns.
fn rules_text(shared: &Shared, turn: u64) -> &'static str {
    if shared.rules_needed(turn) {
        TEACHING_RULES
    } else {
        RULES_SENT
    }
}

/// `japanese`: start and stop practice, show a word, look one up, record a result.
pub struct JapaneseTool(pub(crate) Arc<Shared>);

fn text_arg<'a>(input: &'a Value, action: &str) -> Result<&'a str, AgentError> {
    input
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| AgentError::tool(format!("`text` is required for {action}")))
}

#[async_trait]
impl Tool for JapaneseTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "japanese".into(),
            description: "Practise Japanese with the user, and show how a Japanese word is \
                          written and pronounced. start returns the teaching rules; drill runs \
                          the cards you wrote; show puts a word on screen; result records an \
                          attempt by hand."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["start", "stop", "stop_drill", "show", "drill", "result", "profile", "tuning"]},
                    "focus": {"type": "string", "enum": ["words", "kana", "kanji", "review"],
                              "description": "start/drill; default words"},
                    "cards": {"type": "array", "items": {"type": ["string", "object"]},
                              "description": "drill: the items, see the rules"},
                    "row": {"type": "string", "enum": ROW_NAMES,
                            "description": "start with focus kana only: the row to teach; default the next unstarted one"},
                    "script": {"type": "string", "enum": ["hiragana", "katakana"],
                               "description": "kana only: default hiragana, then katakana once those are started"},
                    "text": {"type": "string",
                             "description": "show/result: the Japanese"},
                    "meaning": {"type": "string", "description": "show: the English"},
                    "correct": {"type": "boolean", "description": "result: was the attempt right"},
                    "shapes_before_phrases": {"type": "boolean",
                        "description": "profile only: false = no kana gating"},
                    "mode": {"type": "string", "enum": ["calibrate", "reset", "status"],
                             "description": "tuning only: voice check, forget it, or say what is eased"}
                },
                "required": ["action"],
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let shared = &self.0;
        match input.get("action").and_then(Value::as_str) {
            Some("start") => {
                let name = input.get("focus").and_then(Value::as_str);
                let focus = Focus::parse(name).ok_or_else(focus_error)?;
                let (row, script) = row_arg(&input, focus)?;
                // Reading the words may load VOICEVOX: off the async thread.
                let shared = Arc::clone(shared);
                let turn = ctx.user_turn;
                tokio::task::spawn_blocking(move || {
                    start(&shared, focus, row.as_deref(), script, turn)
                })
                .await
                .map_err(|e| AgentError::tool(format!("could not start practice: {e}")))
            }
            Some("stop") => {
                shared.ui.show(None);
                Ok(shared.stop())
            }
            Some("stop_drill") => {
                let was_running = shared.has_drill();
                let summary = shared.stop_drill();
                if was_running {
                    shared.ui.show(None);
                }
                Ok(summary)
            }
            Some("show") => {
                let text = text_arg(&input, "show")?.to_owned();
                let meaning = input.get("meaning").and_then(Value::as_str);
                show(shared, text, meaning).await
            }
            Some("drill") => drill(shared, &input, ctx.user_turn).await,
            Some("result") => {
                let text = text_arg(&input, "result")?;
                let correct = input
                    .get("correct")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| {
                        AgentError::tool("`correct` (true or false) is required for result")
                    })?;
                // The drill grades and counts by itself: a result from the model would be counted
                // twice, or against the wrong item.
                if shared.has_drill() {
                    return Err(AgentError::tool(
                        "A drill is running and grades every attempt by itself: do not call \
                         result. Answer the learner and say the drill's prompt.",
                    ));
                }
                Ok(
                    match shared.record(text, correct).map_err(AgentError::tool)? {
                        Some(item) => format!("Next: {}", item.line()),
                        None => "That's all for today.".to_owned(),
                    },
                )
            }
            Some("profile") => {
                let on = input
                    .get("shapes_before_phrases")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| {
                        AgentError::tool(
                            "`shapes_before_phrases` (true or false) is required for profile",
                        )
                    })?;
                Ok(format!("Saved. {}", shared.set_shapes_first(on)))
            }
            Some("tuning") => tuning(shared, input.get("mode").and_then(Value::as_str)),
            _ => Err(AgentError::tool(
                "`action` must be start, stop, stop_drill, show, drill, result, profile or tuning",
            )),
        }
    }
}

/// What a bad `focus` is told.
fn focus_error() -> AgentError {
    AgentError::tool("`focus` must be words, kana, kanji or review")
}

/// `drill`: run the `cards` the model wrote. Each reading is checked, the cards are kept in the
/// deck, and a drill over them begins.
async fn drill(shared: &Arc<Shared>, input: &Value, turn: u64) -> Result<String, AgentError> {
    let focus = Focus::parse(input.get("focus").and_then(Value::as_str)).ok_or_else(focus_error)?;
    if !focus.planned_by_model() {
        return Err(AgentError::tool(
            "drill is for cards you wrote: use focus words or kanji. \
             Kana and reviews run with japanese start.",
        ));
    }
    let cards = input
        .get("cards")
        .ok_or_else(|| AgentError::tool("`cards` is required for drill"))?;
    let drafts = parse::drafts(cards).map_err(AgentError::tool)?;
    // Checking the readings may load VOICEVOX: off the async thread.
    let owned = Arc::clone(shared);
    let dealt = tokio::task::spawn_blocking(move || owned.start_cards(focus, &drafts))
        .await
        .map_err(|e| AgentError::tool(format!("could not start the drill: {e}")))?
        .map_err(AgentError::tool)?;
    Ok(drill_result(shared, focus, &dealt, turn))
}

/// What the model is told after a drill of its cards began: what was changed or left out, and
/// the line to say.
fn drill_result(shared: &Shared, focus: Focus, dealt: &Dealt, turn: u64) -> String {
    let opening = shared.drill_opening();
    if let Some((_, card)) = &opening {
        shared.ui.show(Some(card.clone()));
    }
    let mut out = format!(
        "{}\n\nDrill on {}. {}",
        rules_text(shared, turn),
        focus.name(),
        shared.profile_line()
    );
    if !dealt.told.is_empty() {
        out.push_str(&format!(
            " Tell the learner briefly: {}.",
            dealt.told.join("; ")
        ));
    }
    if !dealt.unverified.is_empty() {
        out.push_str(
            " Some readings could not be confirmed (no voice dictionary): they are practised but \
             not recorded.",
        );
    }
    if let Some((line, _)) = opening {
        out.push_str(&format!(
            " A drill runs by itself now and grades each attempt by listening. \
             Reply with exactly this and nothing else: \"{line}\""
        ));
    }
    out
}

/// `tuning`: the opt-in voice check, forgetting the tuning, or what is eased.
fn tuning(shared: &Shared, mode: Option<&str>) -> Result<String, AgentError> {
    match mode.map(str::trim) {
        Some("calibrate") => match shared.start_voice_check() {
            Ok((line, card)) => {
                shared.ui.show(Some(card));
                Ok(format!(
                    "Voice check started. It runs by itself now, is not graded and keeps only \
                     numbers. Reply with exactly this and nothing else: \"{line}\""
                ))
            }
            Err(why) => Ok(why.to_owned()),
        },
        Some("reset") => Ok(format!(
            "Voice tuning cleared. Tell the learner: \"{}\"",
            shared.reset_tuning()
        )),
        Some("status") => Ok(shared.tuning_status()),
        _ => Err(AgentError::tool(
            "`mode` must be calibrate, reset or status for tuning",
        )),
    }
}

/// The `row` and `script` of a `start`: only for kana. The row is one of [`ROW_NAMES`]; with
/// `script` katakana it becomes that script's row (`k` is `kata-k`). `long` is katakana only.
fn row_arg(input: &Value, focus: Focus) -> Result<(Option<String>, Option<Script>), AgentError> {
    let text = |key: &str| {
        input
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|r| !r.is_empty())
    };
    let (row, script) = (text("row"), text("script"));
    if focus != Focus::Kana {
        if row.is_some() {
            return Err(AgentError::tool("`row` is only for focus kana"));
        }
        if script.is_some() {
            return Err(AgentError::tool("`script` is only for focus kana"));
        }
        return Ok((None, None));
    }
    let script = script
        .map(|name| {
            Script::parse(name)
                .ok_or_else(|| AgentError::tool("`script` must be hiragana or katakana"))
        })
        .transpose()?;
    let Some(row) = row else {
        return Ok((None, script));
    };
    if row == "long" && script != Some(Script::Katakana) {
        return Err(AgentError::tool(
            "row `long` is the katakana long mark: add script=katakana",
        ));
    }
    // A row of the other script than the one named cannot be meant; the row wins.
    let bare = row.strip_prefix("kata-").unwrap_or(row);
    let script = if rows::is_katakana_row(row) {
        Script::Katakana
    } else {
        script.unwrap_or(Script::Hiragana)
    };
    let named = rows::named(bare, script);
    if !rows::is_row(&named) {
        return Err(AgentError::tool(format!(
            "unknown row `{row}`; the rows are {}",
            ROW_NAMES.join(", ")
        )));
    }
    Ok((Some(named), Some(script)))
}

/// What `start` adds for a focus the model plans: it has no items to hand over.
const PLAN_NOTE: &str = " Plan the lesson yourself from the learner line: send 3 to 6 new \
    items with japanese drill (rule 10). When something is due, offer japanese start \
    focus=review first.";

/// `start`: practice on, the rules, today's items, and the "Today's practice" card. A drill
/// saved earlier today is picked up where it stopped.
fn start(
    shared: &Shared,
    focus: Focus,
    row: Option<&str>,
    script: Option<Script>,
    turn: u64,
) -> String {
    let started = shared.start(focus, row, script);
    if let Some(due) = started.nothing_new {
        return format!(
            "{}\n\nNothing new today; {due} are due. Tell the learner so in one sentence and \
             ask if they want to review those or stop. If they say yes, call japanese start \
             again (or they say \"more\") and the review starts. {}",
            rules_text(shared, turn),
            shared.profile_line()
        );
    }
    let items = started.items;
    let opening = shared.drill_opening();
    let card = match &opening {
        Some((_, card)) => Some(card.clone()),
        None => (!items.is_empty()).then(|| practice_card(&items)),
    };
    shared.ui.show(card);
    let mut out = format!(
        "{}\n\nPractice on ({}). {}",
        rules_text(shared, turn),
        focus.name(),
        shared.profile_line()
    );
    if let (true, Some((line, _))) = (started.resumed, &opening) {
        out.push_str(&format!(
            " The drill is still running (or resumed from earlier today) and grades each \
             attempt by listening. Reply with exactly this and nothing else: \"{line}\""
        ));
        return out;
    }
    if focus.planned_by_model() {
        out.push_str(PLAN_NOTE);
        return out;
    }
    if items.is_empty() {
        out.push_str(" Nothing is due and no new items are left today.");
        return out;
    }
    if let Some((line, _)) = opening {
        out.push_str(&format!(
            " A drill runs by itself now and grades each attempt by listening. \
             Reply with exactly this and nothing else: \"{line}\""
        ));
    }
    out.push_str(" Today:");
    for item in &items {
        out.push('\n');
        out.push_str(&item.line());
    }
    out
}

/// The card listing today's items, each word with its reading as ruby.
fn practice_card(items: &[Item]) -> Card {
    Card {
        title: "Today's practice".to_owned(),
        rows: items
            .iter()
            .map(|item| {
                vec![
                    Segment {
                        text: item.drill.text.clone(),
                        ruby: item.ruby().map(str::to_owned),
                        tone: Tone::Normal,
                    },
                    Segment {
                        text: format!("  {}", item.gloss()),
                        ruby: None,
                        tone: Tone::Dim,
                    },
                ]
            })
            .collect(),
        footer: None,
        ..Card::default()
    }
}

/// `show`: work out the reading (off the async thread: VOICEVOX may need to load), put the card
/// up and describe it in one line.
async fn show(
    shared: &Arc<Shared>,
    text: String,
    meaning: Option<&str>,
) -> Result<String, AgentError> {
    let owned = Arc::clone(shared);
    let query = text.clone();
    let reading =
        tokio::task::spawn_blocking(move || reading::read(&query, Some(&*owned.analyzer)))
            .await
            .map_err(|e| AgentError::tool(format!("could not read the text: {e}")))?;
    let meaning = meaning
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_owned)
        .or_else(|| shared.taught_meaning(&text));
    // A running drill keeps its card: the learner is still on its item.
    let drilling = shared.has_drill();
    if !drilling {
        shared.ui.show(Some(show_card(
            &text,
            meaning.as_deref(),
            &reading,
            &shared.known_kana(),
        )));
    }
    let hints = shape_hints(&text);
    let mut line = describe(&reading);
    if let Some(hints) = &hints {
        line.push_str(&hints.describe());
    }
    let prompt = shared.shown(Shown {
        kana: reading.kana.clone(),
        hint: hints.map(|h| h.joined()),
        text,
    });
    if let Some(prompt) = prompt {
        line.push_str(&format!(
            ". The drill is still running and its card is still on screen. Answer in a \
             sentence, then end with exactly: \"{prompt}\". Never score attempts yourself."
        ));
    }
    Ok(line)
}

/// The shape hints of a short text of kana.
struct ShapeHints(Vec<(char, String)>);

impl ShapeHints {
    /// For the tool result: use these hints, do not invent shapes.
    fn describe(&self) -> String {
        match self.0.as_slice() {
            [(kana, hint)] => format!(". Shape hint for 「{kana}」: \"{hint}\" (use only this)"),
            _ => format!(". Shape hints: {} (use only these)", self.joined()),
        }
    }

    /// One hint bare, several as `「あ」: hint; 「め」: hint`.
    fn joined(&self) -> String {
        match self.0.as_slice() {
            [(_, hint)] => hint.clone(),
            many => many
                .iter()
                .map(|(kana, hint)| format!("「{kana}」: {hint}"))
                .collect::<Vec<_>>()
                .join("; "),
        }
    }
}

/// The most characters of a text whose kana get a shape hint.
const MAX_HINT_CHARS: usize = 4;

/// The shape hint of each hiragana of `text`, when it is a short text.
fn shape_hints(text: &str) -> Option<ShapeHints> {
    if text.chars().count() > MAX_HINT_CHARS {
        return None;
    }
    let hints: Vec<(char, String)> = text
        .chars()
        .filter_map(|c| Some((c, hints::shape(&c.to_string())?)))
        .collect();
    (!hints.is_empty()).then_some(ShapeHints(hints))
}

fn segment(text: impl Into<String>, tone: Tone) -> Segment {
    Segment {
        text: text.into(),
        ruby: None,
        tone,
    }
}

/// The card for a word: the text (with its reading above when it has kanji), the reading with
/// the high moras in the accent colour, the romaji, the meaning, and the voice credit. Kana in
/// the text that the learner has not started are in the warning tone (once they know any).
fn show_card(text: &str, meaning: Option<&str>, reading: &Reading, known: &KnownKana) -> Card {
    let mut rows = Vec::new();
    if romaji::is_kana(text) && !known.is_empty() {
        rows.push(
            known
                .runs(text)
                .into_iter()
                .map(|(run, unknown)| segment(run, if unknown { Tone::Warn } else { Tone::Normal }))
                .collect(),
        );
    } else {
        rows.push(vec![Segment {
            text: text.to_owned(),
            ruby: (!romaji::is_kana(text) && reading.kana != text).then(|| reading.kana.clone()),
            tone: Tone::Normal,
        }]);
    }
    let mut kana_row = Vec::new();
    if reading.has_pitch() {
        for (i, phrase) in reading.phrases.iter().enumerate() {
            if i > 0 {
                kana_row.push(segment(" ", Tone::Normal));
            }
            for mora in phrase {
                let tone = if mora.high {
                    Tone::Accent
                } else {
                    Tone::Normal
                };
                kana_row.push(segment(mora.kana.clone(), tone));
            }
        }
    } else {
        kana_row.push(segment(reading.kana.clone(), Tone::Normal));
    }
    rows.push(kana_row);
    if let Some(romaji) = &reading.romaji {
        rows.push(vec![segment(romaji.clone(), Tone::Dim)]);
    }
    if let Some(meaning) = meaning {
        rows.push(vec![segment(meaning, Tone::Normal)]);
    }
    Card {
        title: "Japanese".to_owned(),
        rows,
        footer: reading.credit.clone(),
        ..Card::default()
    }
}

/// `あめ, ame, pitch: high-low (A-me)`; the parts that are unknown are left out.
fn describe(reading: &Reading) -> String {
    let mut line = reading.kana.clone();
    if let Some(romaji) = &reading.romaji {
        line.push_str(", ");
        line.push_str(romaji);
    }
    if let Some(pitch) = reading.pitch() {
        line.push_str(", pitch: ");
        line.push_str(&pitch);
    }
    line
}

#[cfg(test)]
mod card_tests;
#[cfg(test)]
mod tests;
