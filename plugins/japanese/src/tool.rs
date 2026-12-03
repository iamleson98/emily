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

use crate::content::Hit;
use crate::hints;
use crate::profile::KnownKana;
use crate::reading::{self, Reading};
use crate::romaji;
use crate::rows::{self, ROW_NAMES, Script};
use crate::session::{Focus, Item, Shared, Shown, vocab_line};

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
8. While a drill runs you only get the turns that are not attempts. Answer briefly; a rule step is only listened to, not graded, and a side-by-side step is practice, not a test. Always end with the drill's prompt. Never score, count or praise attempts yourself, and never call result: the drill does. When a set ends and they want more, call japanese start; do not invent exercises.
9. The transcript of short Japanese is unreliable (\"Okay.\", \"Sir.\"). Judge an attempt only from the recogniser note, never from the transcript; if there is no recogniser note twice in a row, judge kindly from the transcript and move on.
10. Without a drill (words by hand): say the item, then \"Repeat after me: 「…」\"; when the note says it was right call japanese result correct=true; after a second miss say it in syllables, call result correct=false and move on. Explain grammar only when asked, briefly, with one example.
11. When they want to stop, call japanese stop and give a one-sentence summary.";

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
                          written and pronounced. start returns the teaching rules and today's \
                          items; show puts a word on screen; result records an attempt."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["start", "stop", "stop_drill", "show", "lookup", "result", "profile", "tuning"]},
                    "focus": {"type": "string", "enum": ["words", "phrases", "kana", "conversation"],
                              "description": "start only; default words"},
                    "row": {"type": "string", "enum": ROW_NAMES,
                            "description": "start with focus kana only: the row to teach; default the next unstarted one"},
                    "script": {"type": "string", "enum": ["hiragana", "katakana"],
                               "description": "kana only: default hiragana, then katakana once those are started"},
                    "text": {"type": "string",
                             "description": "show/result: the Japanese; lookup: a word to search"},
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
                let focus = Focus::parse(name).ok_or_else(|| {
                    AgentError::tool("`focus` must be words, phrases, kana or conversation")
                })?;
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
            Some("lookup") => Ok(lookup(shared, text_arg(&input, "lookup")?)),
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
                Ok(match shared.record(text, correct) {
                    Some(item) => format!("Next: {}", item.line),
                    None => "That's all for today.".to_owned(),
                })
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
                "`action` must be start, stop, stop_drill, show, lookup, result, profile or tuning",
            )),
        }
    }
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
    if started.needs_kana {
        return format!(
            "Practice not started: the learner cannot read {} yet, because they have not \
             started the kana these need. Tell them so in one sentence and teach kana first: \
             offer japanese start focus=kana. {}",
            match focus {
                Focus::Phrases => "any phrases",
                Focus::Conversation => "enough words for conversation",
                _ => "any words",
            },
            shared.profile_line()
        );
    }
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
        Some((_, card)) => card.clone(),
        None => practice_card(&items),
    };
    shared.ui.show(Some(card));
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
        out.push_str(&item.line);
    }
    if focus == Focus::Conversation {
        out.push_str("\nUse these words in short role-plays (a shop, a greeting).");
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
                        text: item.key.clone(),
                        ruby: item.ruby.clone(),
                        tone: Tone::Normal,
                    },
                    Segment {
                        text: format!("  {}", item.gloss),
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
    let reading = tokio::task::spawn_blocking(move || {
        reading::read(&query, Some(&*owned.analyzer), owned.pack)
    })
    .await
    .map_err(|e| AgentError::tool(format!("could not read the text: {e}")))?;
    let meaning = meaning
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_owned)
        .or_else(|| shared.pack.find(&text).map(|v| v.meaning.clone()));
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

/// `lookup`: up to five entries, one per line.
fn lookup(shared: &Shared, query: &str) -> String {
    let hits = shared.pack.search(query, 5);
    if hits.is_empty() {
        return "No match.".to_owned();
    }
    hits.iter()
        .map(|hit| match hit {
            Hit::Vocab(v) => vocab_line(v, false),
            Hit::Grammar(g) => format!("grammar: {} | {} | {}", g.title, g.structure, g.meaning),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use chrono::NaiveDate;
    use emily_plugin::{CardSink, Plugin};
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::JapanesePlugin;
    use crate::config::Config;
    use crate::reading::fake::Fake;

    /// A plugin with the fake analyzer, a scratch data dir and a card log.
    struct Rig {
        plugin: JapanesePlugin,
        tool: Arc<dyn Tool>,
        cards: Arc<Mutex<Vec<Option<Card>>>>,
        dir: tempfile::TempDir,
        fake: Arc<crate::score::fake::Fake>,
        /// The day of December 2026 it is.
        day: Arc<std::sync::atomic::AtomicU32>,
    }

    fn rig_with(config: Config) -> Rig {
        rig_scoring(config, crate::score::fake::Fake::default())
    }

    fn rig_scoring(config: Config, checker: crate::score::fake::Fake) -> Rig {
        rig_full(config, checker, Arc::new(Fake))
    }

    fn rig_full(
        config: Config,
        checker: crate::score::fake::Fake,
        analyzer: Arc<dyn crate::reading::Analyzer>,
    ) -> Rig {
        let fake = Arc::new(checker);
        let dir = tempfile::tempdir().unwrap();
        let cards = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&cards);
        let day = Arc::new(std::sync::atomic::AtomicU32::new(1));
        let clock = Arc::clone(&day);
        let plugin = JapanesePlugin::from_parts(
            config,
            dir.path().join("progress.json"),
            CardSink::new(move |card| log.lock().unwrap().push(card)),
            analyzer,
            Arc::clone(&fake) as Arc<dyn crate::score::Checker>,
            move || {
                let day = clock.load(std::sync::atomic::Ordering::SeqCst);
                NaiveDate::from_ymd_opt(2026, 12, day).unwrap()
            },
        );
        let tool = plugin.tools().remove(0);
        Rig {
            plugin,
            tool,
            cards,
            dir,
            fake,
            day,
        }
    }

    fn rig() -> Rig {
        rig_with(Config::default())
    }

    fn ctx() -> ToolContext {
        ToolContext {
            workspace: std::path::PathBuf::new(),
            http: reqwest::Client::new(),
            config: Arc::new(emily_core::Config::default()),
            cancel: CancellationToken::new(),
            recent_history: Arc::new(Vec::new()),
            user_text: Arc::from(""),
            user_turn: 0,
            stt_confidence: None,
            progress: None,
            confirm: None,
            taint: Arc::default(),
            prior_taint: Arc::default(),
            prior_private: false,
        }
    }

    impl Rig {
        /// The learner has started every kana, so words and phrases can be practised.
        fn know_kana(&self) {
            self.plugin.shared().know_all_kana();
        }

        async fn call(&self, input: Value) -> Result<String, AgentError> {
            self.tool.call(input, &ctx()).await
        }
        async fn ok(&self, input: Value) -> String {
            self.call(input).await.unwrap()
        }
        fn last_card(&self) -> Option<Card> {
            self.cards.lock().unwrap().last().cloned().flatten()
        }
    }

    fn texts(row: &[Segment]) -> Vec<&str> {
        row.iter().map(|s| s.text.as_str()).collect()
    }

    #[test]
    fn the_schema_is_one_small_tool() {
        let spec = rig().tool.spec();
        assert_eq!(spec.name, "japanese");
        assert!(spec.description.len() < 300);
        assert_eq!(
            spec.input_schema["properties"]["action"]["enum"],
            json!([
                "start",
                "stop",
                "stop_drill",
                "show",
                "lookup",
                "result",
                "profile",
                "tuning"
            ])
        );
        assert_eq!(spec.input_schema["required"], json!(["action"]));
        let rows = spec.input_schema["properties"]["row"]["enum"]
            .as_array()
            .unwrap();
        assert_eq!(rows.len(), ROW_NAMES.len());
        assert!(rows.contains(&json!("dakuten-k")) && rows.contains(&json!("n-solo")));
        assert_eq!(rig().tool.spoken_hint(&json!({"action": "start"})), None);
        assert_eq!(rig().plugin.tools().len(), 1);
    }

    #[tokio::test]
    async fn start_returns_rules_and_a_few_items_and_turns_the_policy_on() {
        let rig = rig();
        rig.know_kana();
        assert_eq!(rig.plugin.listen_policy(), None);
        assert_eq!(rig.plugin.note(), None);
        let out = rig.ok(json!({"action": "start"})).await;
        assert!(out.starts_with("Teaching rules:"));
        assert!(out.contains("Practice on (words)."));
        let (rules, items) = out.split_once("Today:\n").unwrap();
        assert!(rules.contains("「」") && rules.contains("result correct=true"));
        assert!(
            rules.contains("row=") && rules.contains("dakuten-k"),
            "{rules}"
        );
        let lines: Vec<&str> = items.lines().collect();
        assert_eq!(lines.len(), 5, "five new words a day by default");
        assert!(lines[0].starts_with("こんにちは (konnichiwa): Hello"));
        assert!(lines[0].contains("e.g. こんにちは、はじめまして。"));
        assert!(items.chars().count() <= 800);
        let policy = rig.plugin.listen_policy().unwrap();
        assert_eq!(policy.languages, Some(vec!["en".into(), "ja".into()]));
        assert_eq!(policy.min_end_silence_ms, Some(1200));
        let card = rig.last_card().unwrap();
        assert_eq!(card.title, "Today's practice");
        assert_eq!(card.rows.len(), 5);
        assert_eq!(card.rows[0][0].text, "こんにちは");
    }

    #[tokio::test]
    async fn start_hands_over_at_most_eight_items() {
        let config = Config {
            new_per_day: 20,
            ..Config::default()
        };
        let rig = rig_with(config);
        rig.know_kana();
        let out = rig.ok(json!({"action": "start"})).await;
        let items = out.split_once("Today:\n").unwrap().1;
        assert_eq!(items.lines().count(), 8);
        assert!(items.chars().count() <= 800);
    }

    #[tokio::test]
    async fn start_with_a_focus_and_a_bad_focus() {
        let rig = rig();
        rig.know_kana();
        let phrases = rig.ok(json!({"action": "start", "focus": "phrases"})).await;
        assert!(phrases.contains("Practice on (phrases)."));
        let conversation = rig
            .ok(json!({"action": "start", "focus": "conversation"}))
            .await;
        assert!(conversation.contains("role-plays"));
        assert!(rig.plugin.note().unwrap().contains("(conversation)"));
        let bad = rig.call(json!({"action": "start", "focus": "kanji"})).await;
        assert!(bad.unwrap_err().to_string().contains("focus"));
    }

    #[tokio::test]
    async fn kana_focus_teaches_the_first_row_then_the_next() {
        let rig = rig();
        let out = rig.ok(json!({"action": "start", "focus": "kana"})).await;
        let items = out.split_once("Today:\n").unwrap().1;
        assert_eq!(items, "あ (a)\nい (i)\nう (u)\nえ (e)\nお (o)");
        for kana in ["あ", "い", "う", "え", "お"] {
            rig.ok(json!({"action": "result", "text": kana, "correct": true}))
                .await;
        }
        // Five new kana a day is the limit: the same day offers nothing new.
        let same_day = rig.ok(json!({"action": "start", "focus": "kana"})).await;
        assert!(
            same_day.contains("Nothing is due and no new items are left today."),
            "{same_day}"
        );
        // The next day: the five are due again, and five more new ones are allowed (cut to fit).
        rig.day.store(2, std::sync::atomic::Ordering::SeqCst);
        let next = rig.ok(json!({"action": "start", "focus": "kana"})).await;
        let items = next.split_once("Today:\n").unwrap().1;
        assert!(items.starts_with("あ (a)"), "{items}");
        assert!(
            items.contains("お (o)\nか (ka)\nき (ki)\nく (ku)"),
            "{items}"
        );
        assert_eq!(items.lines().count(), 8);
    }

    #[tokio::test]
    async fn stop_turns_practice_off_and_summarises() {
        let rig = rig();
        rig.know_kana();
        rig.ok(json!({"action": "start"})).await;
        rig.ok(json!({"action": "result", "text": "こんにちは", "correct": true}))
            .await;
        rig.ok(json!({"action": "result", "text": "こんばんは", "correct": false}))
            .await;
        let summary = rig.ok(json!({"action": "stop"})).await;
        assert_eq!(
            summary,
            "Practice stopped. 2 done, 1 correct; still weak: こんばんは."
        );
        assert_eq!(rig.plugin.listen_policy(), None);
        assert_eq!(rig.plugin.note(), None);
        assert_eq!(rig.last_card(), None);
        assert_eq!(rig.cards.lock().unwrap().last(), Some(&None));
        assert_eq!(
            rig.ok(json!({"action": "stop"})).await,
            "Practice was not on."
        );
    }

    #[tokio::test]
    async fn show_builds_the_card_and_a_one_line_result() {
        let rig = rig();
        let line = rig
            .ok(json!({"action": "show", "text": "雨", "meaning": "rain"}))
            .await;
        assert_eq!(line, "あめ, ame, pitch: high-low (A-me)");
        let card = rig.last_card().unwrap();
        assert_eq!(card.rows.len(), 4);
        assert_eq!(card.rows[0][0].text, "雨");
        assert_eq!(card.rows[0][0].ruby.as_deref(), Some("あめ"));
        assert_eq!(texts(&card.rows[1]), ["あ", "め"]);
        assert_eq!(card.rows[1][0].tone, Tone::Accent);
        assert_eq!(card.rows[1][1].tone, Tone::Normal);
        assert_eq!(texts(&card.rows[2]), ["ame"]);
        assert_eq!(card.rows[2][0].tone, Tone::Dim);
        assert_eq!(texts(&card.rows[3]), ["rain"]);
        assert_eq!(card.footer.as_deref(), Some("VOICEVOX:No.7"));
        let low_start = rig.ok(json!({"action": "show", "text": "橋"})).await;
        assert_eq!(low_start, "はし, hashi, pitch: low-high (ha-SHI)");
        let card = rig.last_card().unwrap();
        assert_eq!(card.rows[1][0].tone, Tone::Normal);
        assert_eq!(card.rows[1][1].tone, Tone::Accent);
    }

    #[tokio::test]
    async fn show_without_the_voice_uses_the_pack_and_says_nothing_about_pitch() {
        let rig = rig();
        let line = rig
            .ok(json!({"action": "show", "text": "ありがとう"}))
            .await;
        assert_eq!(line, "ありがとう, arigatou");
        let card = rig.last_card().unwrap();
        assert_eq!(card.footer, None);
        assert_eq!(card.rows[0][0].ruby, None, "kana needs no ruby");
        assert_eq!(texts(&card.rows[1]), ["ありがとう"]);
        assert!(card.rows.len() >= 3, "the pack's meaning is shown");
    }

    #[tokio::test]
    async fn lookup_gives_up_to_five_lines() {
        let rig = rig();
        let out = rig.ok(json!({"action": "lookup", "text": "water"})).await;
        assert!(out.lines().count() <= 5 && !out.is_empty());
        assert!(out.contains("みず") || out.contains("water"), "{out}");
        assert_eq!(
            rig.ok(json!({"action": "lookup", "text": "qqqq"})).await,
            "No match."
        );
    }

    #[tokio::test]
    async fn results_move_words_along_and_name_the_next_one() {
        let rig = rig();
        rig.know_kana();
        rig.ok(json!({"action": "start"})).await;
        let next = rig
            .ok(json!({"action": "result", "text": "こんにちは", "correct": true}))
            .await;
        assert!(next.starts_with("Next: こんばんは"), "{next}");
        // The reading is accepted for a pack word and is recorded under the word.
        rig.ok(json!({"action": "result", "text": "こんばんは", "correct": false}))
            .await;
        let wrong = rig.plugin.shared().entry("こんばんは").unwrap();
        assert_eq!((wrong.level, wrong.wrong), (1, 1));
        let right = rig.plugin.shared().entry("こんにちは").unwrap();
        assert_eq!((right.level, right.correct), (1, 1));
        let saved = std::fs::read_to_string(rig.dir.path().join("progress.json")).unwrap();
        assert!(saved.contains("こんにちは") && saved.contains("こんばんは"));
    }

    #[tokio::test]
    async fn after_the_last_item_of_the_day_it_says_so() {
        let config = Config {
            new_per_day: 1,
            ..Config::default()
        };
        let rig = rig_with(config);
        rig.know_kana();
        let out = rig.ok(json!({"action": "start"})).await;
        assert_eq!(out.split_once("Today:\n").unwrap().1.lines().count(), 1);
        let done = rig
            .ok(json!({"action": "result", "text": "こんにちは", "correct": true}))
            .await;
        assert_eq!(done, "That's all for today.");
        let again = rig.ok(json!({"action": "start"})).await;
        assert!(again.contains("Nothing is due"));
    }

    #[tokio::test]
    async fn the_note_tracks_the_session() {
        let rig = rig();
        rig.know_kana();
        rig.ok(json!({"action": "start"})).await;
        assert_eq!(
            rig.plugin.note().as_deref(),
            Some(
                "Japanese practice on (words). Today: 0 done, 0 correct. Learner: knows rows vowels\u{2013}yoon; shapes before phrases."
            )
        );
        rig.ok(json!({"action": "result", "text": "こんにちは", "correct": true}))
            .await;
        rig.ok(json!({"action": "result", "text": "ぬぬ", "correct": false}))
            .await;
        assert_eq!(
            rig.plugin.note().as_deref(),
            Some("Japanese practice on (words). Today: 2 done, 1 correct; weak: ぬぬ.")
        );
        rig.ok(json!({"action": "result", "text": "ぬぬ", "correct": true}))
            .await;
        assert_eq!(
            rig.plugin.note().as_deref(),
            Some("Japanese practice on (words). Today: 3 done, 2 correct.")
        );
    }

    #[tokio::test]
    async fn the_end_of_a_conversation_switches_practice_off() {
        let rig = rig();
        rig.know_kana();
        rig.ok(json!({"action": "start"})).await;
        assert!(rig.plugin.listen_policy().is_some());
        rig.plugin.session_ended();
        assert_eq!(rig.plugin.listen_policy(), None);
        assert_eq!(rig.plugin.note(), None);
        assert_eq!(rig.cards.lock().unwrap().last(), Some(&None));
    }

    fn turn(text: &str) -> emily_plugin::TurnInput {
        emily_plugin::TurnInput {
            text: text.into(),
            language: Some("en".into()),
            confidence: Some(0.7),
            audio: Arc::from(vec![0.0_f32; 9_600]),
        }
    }

    #[tokio::test]
    async fn with_the_scorer_start_runs_a_drill_that_claims_attempts() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("あ"));
        let out = rig.ok(json!({"action": "start", "focus": "kana"})).await;
        assert!(
            out.contains("Reply with exactly this and nothing else: \"5 new kana today. New one: 「あ」. A cross"),
            "{out}"
        );
        assert_eq!(rig.last_card().unwrap().title, "New kana");
        assert!(
            rig.plugin
                .note()
                .unwrap()
                .contains("A drill runs by itself")
        );

        // "Ah." is an attempt; a question is not.
        assert!(rig.plugin.claims(&turn("Ah.")));
        assert!(!rig.plugin.claims(&turn("Why does it look like that?")));
        let reply = rig.plugin.answer(turn("Ah.")).await;
        assert!(
            reply.speech.contains("Next new one: 「い」."),
            "{}",
            reply.speech
        );
        assert_eq!(reply.card.unwrap().hero[0].text, "い");

        // The recogniser wrote "E." but the audio sounded like え: corrected, then moved on.
        rig.fake.say("え");
        let reply = rig.plugin.answer(turn("E.")).await;
        assert_eq!(
            reply.speech,
            "Close: that sounded like 「え」, not 「い」. Again: 「い」."
        );
        assert!(rig.plugin.claims(&turn("Slower.")));
        let reply = rig.plugin.answer(turn("Skip.")).await;
        assert!(
            reply.speech.contains("Next new one: 「う」."),
            "{}",
            reply.speech
        );
        assert_eq!(
            rig.plugin.shared().entry("い"),
            None,
            "meeting a new kana records nothing"
        );

        rig.ok(json!({"action": "stop"})).await;
        assert!(!rig.plugin.claims(&turn("Ah.")));
    }

    #[tokio::test]
    async fn a_kana_written_as_english_is_left_to_the_scorer() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("あ"));
        rig.ok(json!({"action": "start", "focus": "kana"})).await;
        let policy = rig.plugin.listen_policy().unwrap();
        assert_eq!(policy.min_follow_up_secs, Some(30));
        // "Okay." is claimed, and the audio says あ: graded as an attempt.
        assert!(rig.plugin.claims(&turn("Okay.")));
        let reply = rig.plugin.answer(turn("Okay.")).await;
        assert!(
            reply.speech.contains("Next new one: 「い」."),
            "{}",
            reply.speech
        );
        assert_eq!(
            reply.heard, None,
            "a right attempt keeps the transcript line"
        );
        // The audio says え, not い: not counted, and she says what she heard.
        rig.fake.say("え");
        let reply = rig.plugin.answer(turn("Thank you.")).await;
        assert!(
            reply.speech.starts_with("I heard 「え」."),
            "{}",
            reply.speech
        );
        assert_eq!(reply.heard.as_deref(), Some("heard: e · target: i"));
        assert!(rig.plugin.claims(&turn("Okay.")));
        // A real request still goes to the model.
        assert!(!rig.plugin.claims(&turn("Wait.")));
        rig.ok(json!({"action": "stop"})).await;
        assert_eq!(rig.plugin.listen_policy(), None);
    }

    #[tokio::test]
    async fn the_recall_pass_records_results_and_the_end_hands_back() {
        let config = Config {
            new_per_day: 1,
            ..Config::default()
        };
        let rig = rig_scoring(config, crate::score::fake::Fake::saying("こんにちわ"));
        rig.know_kana();
        let out = rig.ok(json!({"action": "start"})).await;
        assert!(
            out.contains("one word today. Repeat after me: 「こんにちは」."),
            "{out}"
        );
        let reply = rig.plugin.answer(turn("Konnichiwa.")).await;
        assert!(
            reply
                .speech
                .contains("How do you say \"Hello / Good afternoon\"?"),
            "{}",
            reply.speech
        );
        let reply = rig.plugin.answer(turn("Konnichiwa.")).await;
        assert!(reply.speech.contains("1 of 1 right"), "{}", reply.speech);
        assert_eq!(rig.plugin.shared().entry("こんにちは").unwrap().correct, 1);
        assert!(
            !rig.plugin.claims(&turn("Konnichiwa.")),
            "the drill is over"
        );
        let note = rig.plugin.note().unwrap();
        assert!(
            note.starts_with(
                "Japanese practice on (words). Today: 1 done, 1 correct. Learner: knows rows vowels\u{2013}yoon; shapes before phrases."
            ),
            "{note}"
        );
        // The model is told the set is over and "more" starts a drill, not an improvised quiz.
        assert!(note.contains("The drill ended."), "{note}");
        assert!(note.contains("call japanese start"), "{note}");
    }

    #[tokio::test]
    async fn a_turn_taken_back_leaves_no_trace_but_a_heard_one_stays() {
        let config = Config {
            new_per_day: 1,
            ..Config::default()
        };
        let rig = rig_scoring(config, crate::score::fake::Fake::saying("こんにちわ"));
        rig.know_kana();
        rig.ok(json!({"action": "start"})).await;
        // Repeat pass, then the recall attempt that is recorded.
        rig.plugin.answer(turn("Konnichiwa.")).await;
        // The learner line shows once after start: take it out of the way.
        rig.plugin.note();
        let before = rig.plugin.note();
        let reply = rig.plugin.answer(turn("Konnichiwa.")).await;
        assert!(reply.speech.contains("1 of 1 right"));
        assert!(rig.plugin.shared().entry("こんにちは").is_some());
        // The user carried on: the step is undone, in memory and on disk.
        rig.plugin.turn_taken_back();
        assert!(rig.plugin.shared().entry("こんにちは").is_none());
        assert_eq!(rig.plugin.note(), before);
        assert!(rig.plugin.claims(&turn("Konnichiwa.")), "the drill is back");
        // Asked twice, it does nothing more.
        rig.plugin.turn_taken_back();
        // Answered again (joined with the rest), and this time heard: it stands.
        let reply = rig.plugin.answer(turn("Konnichiwa.")).await;
        assert!(reply.speech.contains("1 of 1 right"));
        assert_eq!(rig.plugin.shared().entry("こんにちは").unwrap().correct, 1);
    }

    /// Reads every text as one flat five-mora phrase (こんにちは).
    struct OnePhrase;

    impl crate::reading::Analyzer for OnePhrase {
        fn analyze(&self, _text: &str) -> Result<crate::reading::Analysis, String> {
            Ok(crate::reading::Analysis {
                phrases: vec![crate::reading::Phrase {
                    moras: ["コ", "ン", "ニ", "チ", "ワ"].map(String::from).to_vec(),
                    accent: 5,
                }],
                credit: None,
            })
        }
    }

    #[tokio::test]
    async fn a_pitch_only_miss_is_right_in_the_spaced_review_but_kept_in_the_note() {
        let config = Config {
            new_per_day: 1,
            ..Config::default()
        };
        let rig = rig_full(
            config,
            crate::score::fake::Fake::saying("こんにちわ"),
            Arc::new(OnePhrase),
        );
        rig.know_kana();
        // The first transition (low to high) is heard falling.
        rig.fake.sound_pitch(&[Some(-3.0), None, None, None]);
        rig.ok(json!({"action": "start"})).await;
        let reply = rig.plugin.answer(turn("Konnichiwa.")).await;
        assert_eq!(
            reply.speech,
            "Sounds right. Pitch: 「こんにちは」 starts low and rises. Again: 「こんにちは」."
        );
        let reply = rig.plugin.answer(turn("Konnichiwa.")).await;
        assert!(
            reply.speech.starts_with("Let's move on"),
            "{}",
            reply.speech
        );
        assert_eq!(rig.plugin.shared().entry("こんにちは"), None);
        // Recall: the sounds are right, so the review counts it as right.
        let reply = rig.plugin.answer(turn("Konnichiwa.")).await;
        assert!(reply.speech.contains("1 of 1 right"), "{}", reply.speech);
        assert!(
            reply.speech.contains("Pitch to practise: 「こんにちは」."),
            "{}",
            reply.speech
        );
        assert_eq!(rig.plugin.shared().entry("こんにちは").unwrap().correct, 1);
        let note = rig.plugin.note().unwrap();
        assert!(note.contains("pitch to practise: こんにちは"), "{note}");
        assert!(
            rig.ok(json!({"action": "stop"}))
                .await
                .contains("pitch: こんにちは")
        );
    }

    #[tokio::test]
    async fn stop_drill_ends_the_drill_and_keeps_practice_on() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("あ"));
        assert_eq!(
            rig.ok(json!({"action": "stop_drill"})).await,
            "No drill was running."
        );
        rig.ok(json!({"action": "start", "focus": "kana"})).await;
        let policy = rig.plugin.listen_policy().unwrap();
        assert_eq!(policy.audio_graded, Some(true));
        assert_eq!(policy.keep_doubtful, Some(true));
        let out = rig.ok(json!({"action": "stop_drill"})).await;
        assert_eq!(
            out,
            "Drill stopped; practice is still on. 0 done, 0 correct."
        );
        assert!(rig.plugin.shared().is_on());
        let policy = rig.plugin.listen_policy().unwrap();
        assert_eq!(policy.keep_doubtful, Some(true));
        assert_eq!(policy.audio_graded, None);
        assert!(!rig.plugin.claims(&turn("Okay.")));
    }

    #[tokio::test]
    async fn an_unclaimed_turn_is_graded_against_the_item_the_model_showed() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("が"));
        rig.know_kana();
        // Practice off: nothing is kept.
        rig.ok(json!({"action": "show", "text": "が"})).await;
        rig.plugin.hear(&turn("Gah."));
        assert_eq!(rig.plugin.note(), None);
        // Practice on with nothing shown yet: no note.
        rig.ok(json!({"action": "stop_drill"})).await;
        rig.ok(json!({"action": "start", "focus": "conversation"}))
            .await;
        rig.plugin.hear(&turn("Gah."));
        assert!(!rig.plugin.note().unwrap().contains("recogniser"));
        // Shown, said right.
        rig.ok(json!({"action": "show", "text": "が"})).await;
        rig.plugin.hear(&turn("Gah."));
        let note = rig.plugin.note().unwrap();
        assert!(
            note.contains(
                "The recogniser checked this turn against 「が」: heard 「が」 (ga), sounds right."
            ),
            "{note}"
        );
        // Said wrong.
        rig.fake.say("か");
        rig.plugin.hear(&turn("Ka."));
        let note = rig.plugin.note().unwrap();
        assert!(
            note.contains("heard 「か」 (ka): not right, the sound was ka not ga."),
            "{note}"
        );
        // A bare "Yes." that sounds wrong may be plain English: no "not right" note.
        rig.fake.say("か");
        rig.plugin.hear(&turn("Yes."));
        let note = rig.plugin.note().unwrap();
        assert!(!note.contains("recogniser checked"), "{note}");
        // Not an attempt at it (a stray small kana): no note.
        rig.fake.say("ゃ");
        rig.plugin.hear(&turn("Yeah."));
        assert!(!rig.plugin.note().unwrap().contains("recogniser checked"));
        // A long turn is not scored, and an old note goes with the next turn.
        rig.fake.say("が");
        rig.plugin.hear(&turn("Gah."));
        let mut long = turn("Gah.");
        long.audio = Arc::from(vec![0.0_f32; 16_000 * 4]);
        rig.plugin.hear(&long);
        assert!(!rig.plugin.note().unwrap().contains("recogniser checked"));
        // A drill grades by itself, and a stop clears what was shown.
        rig.ok(json!({"action": "stop"})).await;
        assert_eq!(rig.plugin.note(), None);
    }

    /// Answer each target in turn with audio that sounds right (the transcript says "Okay.").
    async fn play(rig: &Rig, targets: &[&str]) {
        for target in targets {
            rig.fake.say(target);
            rig.plugin.answer(turn("Okay.")).await;
        }
    }

    #[test]
    fn the_rules_are_short_numbered_and_say_the_stable_things() {
        assert!(TEACHING_RULES.len() < 2_600, "{}", TEACHING_RULES.len());
        for phrase in [
            "Never teach or quiz kana by hand",
            "japanese start focus=kana row=",
            "Never describe a shape unless a tool result gave you the hint",
            "Call japanese show for every item you name",
            "Follow the learner's lead",
            "kana before words or phrases",
            "only get the turns that are not attempts",
            "never from the transcript",
            "call japanese stop",
        ] {
            assert!(TEACHING_RULES.contains(phrase), "{phrase}");
        }
        assert_eq!(TEACHING_RULES.lines().count(), 12);
    }

    #[tokio::test]
    async fn a_row_picks_that_rows_kana() {
        let rig = rig();
        for (row, items) in [
            ("k", "か (ka)\nき (ki)\nく (ku)\nけ (ke)\nこ (ko)"),
            ("dakuten-s", "ざ (za)\nじ (ji)\nず (zu)\nぜ (ze)\nぞ (zo)"),
            ("dakuten-h", "ば (ba)\nび (bi)\nぶ (bu)\nべ (be)\nぼ (bo)"),
            ("n-solo", "ん (n)"),
            ("w", "わ (wa)\nを (wo)"),
        ] {
            let out = rig
                .ok(json!({"action": "start", "focus": "kana", "row": row}))
                .await;
            assert_eq!(out.split_once("Today:\n").unwrap().1, items, "{row}");
            assert!(rig.plugin.note().unwrap().contains(&format!("row {row}")));
        }
        // The whole dakuten row is cut to eight.
        let out = rig
            .ok(json!({"action": "start", "focus": "kana", "row": "dakuten"}))
            .await;
        let items = out.split_once("Today:\n").unwrap().1;
        assert_eq!(items.lines().count(), 8);
        assert!(items.starts_with("が (ga)\nぎ (gi)"), "{items}");
    }

    #[tokio::test]
    async fn a_bad_row_is_explained_and_a_row_needs_kana() {
        let rig = rig();
        let error = rig
            .call(json!({"action": "start", "focus": "kana", "row": "q"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("unknown row `q`"), "{error}");
        for name in ROW_NAMES {
            assert!(error.contains(name), "{name}: {error}");
        }
        let error = rig
            .call(json!({"action": "start", "focus": "words", "row": "k"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("only for focus kana"), "{error}");
        assert!(!rig.plugin.shared().is_on());
    }

    #[tokio::test]
    async fn due_reviews_come_first_then_the_rows_new_kana() {
        let rig = rig();
        for kana in ["あ", "い", "う", "え"] {
            rig.ok(json!({"action": "result", "text": kana, "correct": true}))
                .await;
        }
        // Not due on the day they were learned.
        let out = rig
            .ok(json!({"action": "start", "focus": "kana", "row": "k"}))
            .await;
        assert!(
            out.split_once("Today:\n").unwrap().1.starts_with("か (ka)"),
            "{out}"
        );
        // Due the next day: at most three, then the row's own kana (eight in all).
        rig.day.store(2, std::sync::atomic::Ordering::SeqCst);
        let out = rig
            .ok(json!({"action": "start", "focus": "kana", "row": "k"}))
            .await;
        let items = out.split_once("Today:\n").unwrap().1;
        assert_eq!(
            items,
            "あ (a)\nい (i)\nう (u)\nか (ka)\nき (ki)\nく (ku)\nけ (ke)\nこ (ko)"
        );
    }

    #[tokio::test]
    async fn a_row_that_is_fully_started_is_practised_as_review() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("あ"));
        for kana in ["か", "き", "く", "け", "こ"] {
            rig.ok(json!({"action": "result", "text": kana, "correct": true}))
                .await;
        }
        let out = rig
            .ok(json!({"action": "start", "focus": "kana", "row": "k"}))
            .await;
        let items = out.split_once("Today:\n").unwrap().1;
        assert_eq!(items, "か (ka)\nき (ki)\nく (ku)\nけ (ke)\nこ (ko)");
        // All of it is recall: nothing new to meet.
        assert!(out.contains("5 to review today."), "{out}");
    }

    #[tokio::test]
    async fn start_replaces_a_running_drill_and_a_dakuten_row_is_met_three_at_a_time() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("あ"));
        rig.ok(json!({"action": "start", "focus": "kana"})).await;
        let out = rig
            .ok(json!({"action": "start", "focus": "kana", "row": "dakuten"}))
            .await;
        assert!(
            out.contains("8 new kana today. Two small marks at the top right make a softer, buzzing sound. 「か」 becomes 「が」."),
            "{out}"
        );
        // Anything moves on from the rule, then the first pair.
        let reply = rig.plugin.answer(turn("Okay.")).await;
        assert!(
            reply
                .speech
                .ends_with("「か」 with the marks is 「が」. Say 「が」."),
            "{}",
            reply.speech
        );
        play(&rig, &["が", "ぎ"]).await;
        rig.fake.say("ぐ");
        let reply = rig.plugin.answer(turn("Okay.")).await;
        assert!(
            reply.speech.contains("Now without my help"),
            "recall follows the third: {}",
            reply.speech
        );
        // Another start replaces the drill: it begins again.
        rig.know_kana();
        let out = rig.ok(json!({"action": "start", "focus": "phrases"})).await;
        assert!(out.contains("Practice on (phrases)."), "{out}");
        assert!(rig.plugin.note().unwrap().contains("(phrases)"));
        assert!(!rig.plugin.note().unwrap().contains("が"));
    }

    #[tokio::test]
    async fn stop_drill_clears_the_card_and_show_replaces_a_drill() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("あ"));
        rig.ok(json!({"action": "start", "focus": "kana"})).await;
        assert!(rig.last_card().is_some());
        rig.ok(json!({"action": "stop_drill"})).await;
        assert_eq!(rig.cards.lock().unwrap().last(), Some(&None));
        // No drill: stop_drill leaves a card the model put up.
        rig.ok(json!({"action": "show", "text": "あ"})).await;
        rig.ok(json!({"action": "stop_drill"})).await;
        assert!(rig.last_card().is_some());
        // show does not replace a running drill.
        rig.ok(json!({"action": "start", "focus": "kana"})).await;
        assert!(rig.plugin.claims(&turn("Okay.")));
        rig.ok(json!({"action": "show", "text": "か"})).await;
        assert!(rig.plugin.claims(&turn("Okay.")));
        assert!(rig.plugin.note().unwrap().contains("A drill runs"));
    }

    #[tokio::test]
    async fn show_gives_the_shape_hint_of_a_kana_and_remembers_it() {
        let rig = rig();
        rig.know_kana();
        let line = rig.ok(json!({"action": "show", "text": "め"})).await;
        assert!(
            line.contains(r#"Shape hint for 「め」: "an eye: me means eye""#),
            "{line}"
        );
        let words = rig.ok(json!({"action": "show", "text": "あめ"})).await;
        assert!(words.contains("Shape hints: 「あ」: a cross"), "{words}");
        assert!(words.contains("「め」: an eye"), "{words}");
        // Kanji and long text get none: the model must not invent one.
        let rain = rig.ok(json!({"action": "show", "text": "雨"})).await;
        assert!(!rain.contains("hint"), "{rain}");
        let long = rig
            .ok(json!({"action": "show", "text": "ありがとう"}))
            .await;
        assert!(!long.contains("hint"), "{long}");
        // Off drill, the note names what was shown, with its hint.
        rig.ok(json!({"action": "start", "focus": "conversation"}))
            .await;
        rig.ok(json!({"action": "show", "text": "め"})).await;
        let note = rig.plugin.note().unwrap();
        assert!(
            note.contains(r#"Last shown: 「め」, shape hint: "an eye: me means eye"."#),
            "{note}"
        );
        rig.ok(json!({"action": "show", "text": "雨"})).await;
        assert!(rig.plugin.note().unwrap().contains("Last shown: 「雨」."));
    }

    #[tokio::test]
    async fn after_a_set_more_starts_the_next_one_by_itself() {
        let rig = rig_scoring(
            Config {
                new_per_day: 20,
                ..Config::default()
            },
            crate::score::fake::Fake::saying("か"),
        );
        rig.ok(json!({"action": "start", "focus": "kana", "row": "dakuten"}))
            .await;
        // Not offered while the drill runs, or before one has ended.
        assert!(!rig.plugin.shared().claims(&turn("More.")) || rig.plugin.shared().has_drill());
        play(
            &rig,
            &[
                // Rule, then K group (3 and 2), rule, then S group.
                "か", "が", "ぎ", "ぐ", "ぐ", "ぎ", "が", "げ", "ご", "ご", "げ", "さ", "ざ", "じ",
                "ず", "ず", "じ", "ざ",
            ],
        )
        .await;
        assert!(!rig.plugin.shared().has_drill(), "the set is over");
        for text in ["More.", "Yes", "okay", "Continue", "Next set", "Keep going"] {
            assert!(rig.plugin.claims(&turn(text)), "{text}");
        }
        assert!(!rig.plugin.claims(&turn("Why?")));
        assert!(!rig.plugin.claims(&turn("Stop.")));
        let reply = rig.plugin.answer(turn("More.")).await;
        assert!(
            reply.speech.contains("8 new kana today. Two small marks at the top right make a softer, buzzing sound. 「さ」 becomes 「ざ」."),
            "the same row goes on: {}",
            reply.speech
        );
        assert_eq!(reply.card.unwrap().title, "New rule");
        assert!(rig.plugin.shared().has_drill());
        // Once taken, "more" is nothing special again.
        rig.ok(json!({"action": "stop_drill"})).await;
        assert!(!rig.plugin.claims(&turn("More.")));
    }

    #[tokio::test]
    async fn a_row_with_nothing_new_gives_way_to_the_next_unstarted_row() {
        let rig = rig_scoring(
            Config {
                new_per_day: 20,
                ..Config::default()
            },
            crate::score::fake::Fake::saying("か"),
        );
        rig.ok(json!({"action": "start", "focus": "kana", "row": "k"}))
            .await;
        play(
            &rig,
            &["か", "き", "く", "く", "き", "か", "け", "こ", "こ", "け"],
        )
        .await;
        let reply = rig.plugin.answer(turn("Yes.")).await;
        assert!(
            reply.speech.contains("5 new kana today. New one: 「さ」."),
            "{}",
            reply.speech
        );
    }

    #[tokio::test]
    async fn stopping_or_the_model_teaching_something_else_forgets_the_next_set() {
        for call in [
            json!({"action": "show", "text": "あ"}),
            json!({"action": "result", "text": "か", "correct": true}),
        ] {
            let rig = rig_scoring(
                Config {
                    new_per_day: 20,
                    ..Config::default()
                },
                crate::score::fake::Fake::saying("か"),
            );
            rig.ok(json!({"action": "start", "focus": "kana", "row": "k"}))
                .await;
            play(
                &rig,
                &["か", "き", "く", "く", "き", "か", "け", "こ", "こ", "け"],
            )
            .await;
            assert!(rig.plugin.claims(&turn("Yes.")), "{call}");
            rig.ok(call.clone()).await;
            // The model teaches something of its own now: the old set is not "more".
            assert!(!rig.plugin.claims(&turn("Yes.")), "{call}");
            assert!(!rig.plugin.claims(&turn("More.")), "{call}");
        }
        for call in [json!({"action": "stop"}), json!({"action": "stop_drill"})] {
            let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("か"));
            rig.ok(json!({"action": "start", "focus": "kana", "row": "k"}))
                .await;
            play(
                &rig,
                &["か", "き", "く", "く", "き", "か", "け", "こ", "こ", "け"],
            )
            .await;
            assert!(rig.plugin.claims(&turn("More.")), "{call}");
            rig.ok(call.clone()).await;
            assert!(!rig.plugin.claims(&turn("More.")), "{call}");
        }
    }

    #[tokio::test]
    async fn audio_that_is_no_attempt_pauses_the_drill_and_start_resumes_it() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("ゃ"));
        rig.ok(json!({"action": "start", "focus": "kana"})).await;
        let reply = rig.plugin.answer(turn("Okay.")).await;
        assert_eq!(reply.speech, "That didn't sound like 「あ」. Say 「あ」.");
        assert!(
            reply.heard.as_deref().unwrap().starts_with("heard: "),
            "{:?}",
            reply.heard
        );
        let reply = rig.plugin.answer(turn("Okay.")).await;
        assert!(reply.speech.contains("pause"), "{}", reply.speech);
        assert_eq!(reply.card.unwrap().title, "Paused");
        // Nothing counted, the drill is off, and the model is told why.
        assert!(!rig.plugin.shared().has_drill());
        assert_eq!(rig.plugin.shared().entry("あ"), None);
        let note = rig.plugin.note().unwrap();
        assert!(
            note.contains("paused because the learner seemed to be doing something else"),
            "{note}"
        );
        assert!(!note.contains("A drill runs"), "{note}");
        assert!(!rig.plugin.claims(&turn("Okay.")));
        assert!(
            !rig.plugin.claims(&turn("More.")),
            "a paused drill is not a finished set"
        );
        // The next start of the same focus resumes it.
        let out = rig.ok(json!({"action": "start", "focus": "kana"})).await;
        assert!(out.contains("We were on 「あ」. New one: 「あ」."), "{out}");
        assert!(!out.contains("Today:"), "{out}");
        assert!(rig.plugin.claims(&turn("Okay.")));
        assert!(!rig.plugin.note().unwrap().contains("paused"));
    }

    #[tokio::test]
    async fn a_one_word_command_that_sounds_like_the_kana_is_an_attempt() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("あ"));
        rig.ok(json!({"action": "start", "focus": "kana"})).await;
        // "What." but the audio is right: it was the kana.
        let reply = rig.plugin.answer(turn("What.")).await;
        assert!(
            reply.speech.contains("Next new one: 「い」."),
            "{}",
            reply.speech
        );
        // The audio is wrong for い: the command is run (say it again), nothing is graded.
        rig.fake.say("え");
        let reply = rig.plugin.answer(turn("What.")).await;
        assert!(
            reply.speech.starts_with("New one: 「い」."),
            "{}",
            reply.speech
        );
        assert_eq!(reply.heard, None);
        let reply = rig.plugin.answer(turn("Next.")).await;
        assert!(
            reply.speech.contains("Next new one: 「う」."),
            "{}",
            reply.speech
        );
    }

    #[tokio::test]
    async fn a_miss_is_shown_as_heard_and_target_in_romaji() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("か"));
        rig.ok(json!({"action": "start", "focus": "kana", "row": "dakuten-k"}))
            .await;
        // The rule comes first: any reply moves on, nothing is graded.
        let reply = rig.plugin.answer(turn("Okay.")).await;
        assert_eq!(reply.heard, None);
        let reply = rig.plugin.answer(turn("Okay.")).await;
        assert_eq!(reply.heard.as_deref(), Some("heard: ka · target: ga"));
        rig.fake.say("が");
        let reply = rig.plugin.answer(turn("Okay.")).await;
        assert_eq!(reply.heard, None);
    }

    /// A second plugin over the same data folder, as after a restart.
    fn reopen(rig: &Rig, checker: crate::score::fake::Fake) -> Rig {
        let day = Arc::new(std::sync::atomic::AtomicU32::new(
            rig.day.load(std::sync::atomic::Ordering::SeqCst),
        ));
        let clock = Arc::clone(&day);
        let fake = Arc::new(checker);
        let cards = Arc::new(Mutex::new(Vec::new()));
        let plugin = JapanesePlugin::from_parts(
            Config::default(),
            rig.dir.path().join("progress.json"),
            CardSink::none(),
            Arc::new(Fake),
            Arc::clone(&fake) as Arc<dyn crate::score::Checker>,
            move || {
                let day = clock.load(std::sync::atomic::Ordering::SeqCst);
                NaiveDate::from_ymd_opt(2026, 12, day).unwrap()
            },
        );
        let tool = plugin.tools().remove(0);
        Rig {
            plugin,
            tool,
            cards,
            dir: tempfile::tempdir().unwrap(),
            fake,
            day,
        }
    }

    #[tokio::test]
    async fn a_drill_cut_off_by_the_end_of_the_conversation_is_resumed_the_same_day() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("あ"));
        rig.ok(json!({"action": "start", "focus": "kana"})).await;
        rig.plugin.answer(turn("Okay.")).await;
        rig.plugin.session_ended();
        assert!(!rig.plugin.shared().is_on(), "practice counts reset");
        assert!(rig.dir.path().join("drill.json").is_file());

        // The same day, same focus: where it stopped, even in a new run of the app.
        let next = reopen(&rig, crate::score::fake::Fake::saying("い"));
        let out = next.ok(json!({"action": "start", "focus": "kana"})).await;
        assert!(out.contains("We were on 「い」. New one: 「い」."), "{out}");
        assert_eq!(
            next.last_card().map(|c| c.title),
            None,
            "this rig has its own log"
        );
        assert!(next.plugin.claims(&turn("Okay.")));
        assert!(
            !rig.dir.path().join("drill.json").exists(),
            "it is used up once picked up"
        );
    }

    #[tokio::test]
    async fn a_saved_drill_is_not_resumed_on_another_day_or_for_another_focus() {
        let make = || async {
            let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("あ"));
            rig.ok(json!({"action": "start", "focus": "kana"})).await;
            rig.plugin.session_ended();
            rig
        };
        // Another day: fresh.
        let rig = make().await;
        let next = reopen(&rig, crate::score::fake::Fake::saying("あ"));
        next.day.store(2, std::sync::atomic::Ordering::SeqCst);
        let out = next.ok(json!({"action": "start", "focus": "kana"})).await;
        assert!(!out.contains("We were on"), "{out}");
        assert!(out.contains("5 new kana today."), "{out}");
        // Another focus: fresh, and the old one is gone.
        let rig = make().await;
        rig.know_kana();
        let out = rig.ok(json!({"action": "start", "focus": "phrases"})).await;
        assert!(!out.contains("We were on"), "{out}");
        let out = rig.ok(json!({"action": "start", "focus": "kana"})).await;
        assert!(!out.contains("We were on"), "{out}");
        // Another row asked for: fresh.
        let rig = make().await;
        let out = rig
            .ok(json!({"action": "start", "focus": "kana", "row": "k"}))
            .await;
        assert!(!out.contains("We were on"), "{out}");
        // An explicit stop forgets it.
        let rig = make().await;
        rig.ok(json!({"action": "start", "focus": "kana"})).await;
        rig.ok(json!({"action": "stop"})).await;
        rig.plugin.session_ended();
        assert!(!rig.dir.path().join("drill.json").exists());
    }

    #[tokio::test]
    async fn the_same_row_resumes_and_a_broken_file_is_ignored() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("か"));
        rig.ok(json!({"action": "start", "focus": "kana", "row": "dakuten-k"}))
            .await;
        rig.plugin.session_ended();
        let out = rig
            .ok(json!({"action": "start", "focus": "kana", "row": "dakuten-k"}))
            .await;
        assert!(out.contains("We were on 「が」."), "{out}");
        assert!(rig.plugin.note().unwrap().contains("row dakuten-k"));
        // With no row given, the saved one is kept.
        rig.plugin.session_ended();
        let out = rig.ok(json!({"action": "start", "focus": "kana"})).await;
        assert!(out.contains("We were on 「が」."), "{out}");
        // A file that is not a drill is no drill.
        rig.plugin.session_ended();
        std::fs::write(rig.dir.path().join("drill.json"), "{ nope").unwrap();
        let next = reopen(&rig, crate::score::fake::Fake::saying("か"));
        std::fs::write(rig.dir.path().join("drill.json"), "{ nope").unwrap();
        let out = next.ok(json!({"action": "start", "focus": "kana"})).await;
        assert!(!out.contains("We were on"), "{out}");
    }

    #[tokio::test]
    async fn practice_asks_for_a_long_follow_up_and_a_spoken_nudge() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("あ"));
        rig.know_kana();
        rig.ok(json!({"action": "start", "focus": "conversation"}))
            .await;
        let policy = rig.plugin.listen_policy().unwrap();
        assert_eq!(policy.audio_graded, None);
        assert_eq!(policy.min_follow_up_secs, Some(30), "even without a drill");
        assert_eq!(policy.nudge.as_deref(), Some("Take your time."));
        // Every kana is known, so the drill is a review of one row.
        rig.ok(json!({"action": "start", "focus": "kana", "row": "k"}))
            .await;
        assert_eq!(
            rig.plugin.listen_policy().unwrap().nudge.as_deref(),
            Some("Take your time. Say \"I don't know\" if you're stuck.")
        );
        rig.ok(json!({"action": "stop"})).await;
        assert_eq!(rig.plugin.listen_policy(), None);
    }

    #[tokio::test]
    async fn a_stale_more_offer_does_not_claim_a_yes_meant_for_the_model() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("か"));
        rig.ok(json!({"action": "start", "focus": "kana", "row": "k"}))
            .await;
        play(
            &rig,
            &["か", "き", "く", "く", "き", "か", "け", "こ", "こ", "け"],
        )
        .await;
        assert!(rig.plugin.claims(&turn("Yes.")));
        // The learner said something else first; the model answered it.
        rig.plugin.hear(&turn("Tell me about dakuten."));
        assert!(!rig.plugin.claims(&turn("Yes.")));
    }

    #[tokio::test]
    async fn show_during_a_drill_leaves_it_running_and_gives_the_prompt_back() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("あ"));
        assert!(TEACHING_RULES.contains("show leaves it running"));
        rig.ok(json!({"action": "start", "focus": "kana"})).await;
        rig.plugin.answer(turn("Okay.")).await;
        let cards = rig.cards.lock().unwrap().len();
        let line = rig.ok(json!({"action": "show", "text": "か"})).await;
        assert!(
            line.contains("The drill is still running and its card is still on screen."),
            "{line}"
        );
        assert!(
            line.contains("end with exactly: \"New one: 「い」."),
            "the drill's own prompt comes back: {line}"
        );
        assert!(line.contains("Never score attempts yourself"), "{line}");
        // The card stays the drill's and the drill still grades the next attempt.
        assert_eq!(rig.cards.lock().unwrap().len(), cards);
        assert!(rig.plugin.claims(&turn("Okay.")));
        assert!(
            rig.plugin
                .note()
                .unwrap()
                .contains("A drill runs by itself")
        );
        assert!(!rig.plugin.note().unwrap().contains("Last shown"));
        rig.fake.say("い");
        let reply = rig.plugin.answer(turn("Okay.")).await;
        assert!(
            reply.speech.contains("Next new one: 「う」."),
            "{}",
            reply.speech
        );
        // The same start picks it up where it is; nothing was saved or lost.
        let out = rig.ok(json!({"action": "start", "focus": "kana"})).await;
        assert!(out.contains("We were on 「う」."), "{out}");
        // With no drill running the line has no such sentence.
        rig.ok(json!({"action": "stop_drill"})).await;
        let line = rig.ok(json!({"action": "show", "text": "か"})).await;
        assert!(!line.contains("running"), "{line}");
    }

    #[tokio::test]
    async fn show_forgets_a_pause_note() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("ゃ"));
        rig.ok(json!({"action": "start", "focus": "kana"})).await;
        rig.plugin.answer(turn("Okay.")).await;
        rig.plugin.answer(turn("Okay.")).await;
        assert!(rig.plugin.note().unwrap().contains("paused"));
        rig.ok(json!({"action": "show", "text": "か"})).await;
        assert!(!rig.plugin.note().unwrap().contains("paused"));
    }

    #[tokio::test]
    async fn the_same_start_while_a_drill_runs_keeps_it_and_another_row_replaces_it() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("あ"));
        rig.ok(json!({"action": "start", "focus": "kana"})).await;
        rig.plugin.answer(turn("Okay.")).await;
        let out = rig.ok(json!({"action": "start", "focus": "kana"})).await;
        assert!(out.contains("We were on 「い」."), "{out}");
        let out = rig
            .ok(json!({"action": "start", "focus": "kana", "row": "vowels"}))
            .await;
        assert!(
            out.contains("5 new kana today. New one: 「あ」."),
            "a new row starts fresh: {out}"
        );
        let out = rig
            .ok(json!({"action": "start", "focus": "kana", "row": "k"}))
            .await;
        assert!(out.contains("New one: 「か」."), "{out}");
        let out = rig
            .ok(json!({"action": "start", "focus": "kana", "row": "k"}))
            .await;
        assert!(out.contains("We were on 「か」."), "{out}");
    }

    #[tokio::test]
    async fn only_a_turn_that_could_be_the_shown_item_is_graded() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("か"));
        rig.know_kana();
        rig.ok(json!({"action": "start", "focus": "conversation"}))
            .await;
        rig.ok(json!({"action": "show", "text": "が"})).await;
        // Ordinary English is not an attempt: no "not right" note.
        rig.plugin.hear(&turn("Yes, please explain the dots."));
        assert!(!rig.plugin.note().unwrap().contains("recogniser checked"));
        rig.plugin.hear(&turn("Why?"));
        assert!(!rig.plugin.note().unwrap().contains("recogniser checked"));
        rig.plugin.hear(&turn("Ka."));
        assert!(rig.plugin.note().unwrap().contains("recogniser checked"));
        // A word takes longer to say than the old flat limit.
        rig.ok(json!({"action": "show", "text": "こんにちは"}))
            .await;
        rig.fake.say("こんにちわ");
        let mut slow = turn("Konnichiwa.");
        slow.audio = Arc::from(vec![0.0_f32; 16_000 * 4]);
        rig.plugin.hear(&slow);
        assert!(
            rig.plugin.note().unwrap().contains("sounds right"),
            "{}",
            rig.plugin.note().unwrap()
        );
    }

    #[tokio::test]
    async fn a_recall_miss_does_not_give_the_answer_away() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("き"));
        for kana in ["か", "き", "く", "け", "こ"] {
            rig.ok(json!({"action": "result", "text": kana, "correct": true}))
                .await;
        }
        rig.day.store(2, std::sync::atomic::Ordering::SeqCst);
        rig.ok(json!({"action": "start", "focus": "kana", "row": "k"}))
            .await;
        let reply = rig.plugin.answer(turn("Okay.")).await;
        assert_eq!(reply.heard.as_deref(), Some("heard: ki"));
        // Once it is revealed the target is shown again.
        rig.plugin.answer(turn("I don't know.")).await;
        let reply = rig.plugin.answer(turn("Okay.")).await;
        assert_eq!(reply.heard.as_deref(), Some("heard: ki · target: ka"));
    }

    #[tokio::test]
    async fn a_length_or_pitch_slip_in_a_command_word_is_still_an_attempt() {
        let config = Config {
            new_per_day: 1,
            ..Config::default()
        };
        let rig = rig_full(
            config,
            crate::score::fake::Fake::saying("こんにちわ"),
            Arc::new(OnePhrase),
        );
        rig.know_kana();
        rig.fake.sound_pitch(&[Some(-3.0), None, None, None]);
        rig.ok(json!({"action": "start"})).await;
        // "Next." with the right sounds but the wrong pitch: graded, not skipped.
        let reply = rig.plugin.answer(turn("Next.")).await;
        assert!(
            reply.speech.starts_with("Sounds right. Pitch:"),
            "{}",
            reply.speech
        );
    }

    #[tokio::test]
    async fn a_drill_is_saved_after_every_step() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("あ"));
        rig.ok(json!({"action": "start", "focus": "kana"})).await;
        rig.plugin.answer(turn("Okay.")).await;
        assert!(rig.dir.path().join("drill.json").is_file());
        // The app quit without ending the conversation: the next run picks it up.
        let next = reopen(&rig, crate::score::fake::Fake::saying("い"));
        let out = next.ok(json!({"action": "start", "focus": "kana"})).await;
        assert!(out.contains("We were on 「い」."), "{out}");
        // A finished set leaves nothing saved.
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("か"));
        rig.ok(json!({"action": "start", "focus": "kana", "row": "k"}))
            .await;
        play(
            &rig,
            &["か", "き", "く", "く", "き", "か", "け", "こ", "こ", "け"],
        )
        .await;
        assert!(!rig.dir.path().join("drill.json").exists());
    }

    #[tokio::test]
    async fn bad_calls_are_explained_to_the_model() {
        let rig = rig();
        for input in [
            json!({}),
            json!({"action": "dance"}),
            json!({"action": "show"}),
            json!({"action": "show", "text": "  "}),
            json!({"action": "lookup"}),
            json!({"action": "result", "text": "水"}),
            json!({"action": "result", "correct": true}),
        ] {
            let error = rig.call(input.clone()).await.unwrap_err().to_string();
            assert!(
                error.contains("action") || error.contains("`text`") || error.contains("`correct`"),
                "{input}: {error}"
            );
        }
    }

    /// Start every kana of the `s` row, so they can be reviewed.
    async fn learn_s_row(rig: &Rig) {
        for kana in ["さ", "し", "す", "せ", "そ"] {
            rig.ok(json!({"action": "result", "text": kana, "correct": true}))
                .await;
        }
    }

    /// Review the `s` row, saying そ for す `slips` times before getting it right (a Japanese
    /// transcript, so each one is graded), and everything else right. The set ends.
    async fn review_s(rig: &Rig, slips: u32) -> emily_plugin::TurnReply {
        rig.ok(json!({"action": "start", "focus": "kana", "row": "s"}))
            .await;
        play(rig, &["さ", "し"]).await;
        for _ in 0..slips {
            rig.fake.say("そ");
            rig.plugin.answer(turn("そ")).await;
        }
        play(rig, &["す", "せ"]).await;
        rig.fake.say("そ");
        rig.plugin.answer(turn("Okay.")).await;
        // The one that was missed comes back at the end.
        rig.fake.say("す");
        rig.plugin.answer(turn("Okay.")).await
    }

    #[tokio::test]
    async fn a_wrong_sound_is_logged_saved_and_told_to_the_model() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("さ"));
        learn_s_row(&rig).await;
        // Two slips in one drill count once: only a second drill makes it a habit.
        review_s(&rig, 2).await;
        assert!(!rig.plugin.shared().profile_line().contains("mixes up"));
        let reply = review_s(&rig, 1).await;
        assert!(
            reply.speech.contains("That's the S row set"),
            "{}",
            reply.speech
        );
        let profile = rig.plugin.shared().profile_line();
        assert_eq!(
            profile,
            "Learner: knows rows s; shapes before phrases; mixes up す/そ."
        );
        // The note and the start result carry the same short line.
        // The note carries the line once after start (here: the first note), not every turn.
        assert!(rig.plugin.note().is_none() || !rig.plugin.note().unwrap().contains("Learner:"));
        let out = rig.ok(json!({"action": "start", "focus": "kana"})).await;
        assert!(out.contains(&profile), "{out}");
        // The log is saved with the progress, and a profile file sits beside it.
        let saved = std::fs::read_to_string(rig.dir.path().join("progress.json")).unwrap();
        assert!(saved.contains("す>そ"), "{saved}");
        let file = std::fs::read_to_string(rig.dir.path().join("profile.json")).unwrap();
        let json: Value = serde_json::from_str(&file).unwrap();
        assert_eq!(json["known_rows"], json!(["s"]));
        assert_eq!(json["shapes_before_phrases"], json!(true));
        assert_eq!(json["confusions"][0]["target"], json!("す"));
        assert_eq!(json["confusions"][0]["count"], json!(2));
    }

    #[tokio::test]
    async fn a_confusion_seen_twice_gets_a_contrast_in_the_next_drill() {
        let rig = rig_scoring(
            Config {
                new_per_day: 20,
                ..Config::default()
            },
            crate::score::fake::Fake::saying("さ"),
        );
        learn_s_row(&rig).await;
        // One slip is not enough: the next drill is the five recalls.
        review_s(&rig, 1).await;
        assert!(!rig.plugin.shared().profile_line().contains("mixes up"));
        rig.ok(json!({"action": "start", "focus": "kana", "row": "s"}))
            .await;
        assert!(rig.plugin.note().unwrap().contains("step 1 of 5"));
        // A second slip makes it two.
        play(&rig, &["さ", "し"]).await;
        rig.fake.say("そ");
        rig.plugin.answer(turn("そ")).await;
        play(&rig, &["す", "せ", "そ", "す"]).await;
        assert!(
            rig.plugin
                .shared()
                .profile_line()
                .contains("mixes up す/そ")
        );
        // Now one comparison follows the group.
        rig.ok(json!({"action": "start", "focus": "kana", "row": "s"}))
            .await;
        assert!(rig.plugin.note().unwrap().contains("step 1 of 6"));
        play(&rig, &["さ", "し", "す", "せ"]).await;
        rig.fake.say("そ");
        let reply = rig.plugin.answer(turn("Okay.")).await;
        assert!(
            reply
                .speech
                .ends_with("A quick comparison. This is 「そ」, this is 「す」. Say 「す」."),
            "{}",
            reply.speech
        );
        let card = reply.card.unwrap();
        assert_eq!(card.title, "Compare");
        assert_eq!(card.hero.len(), 2);
        // Said right: graded against す like practice, not recorded; the set ends.
        rig.fake.say("す");
        let reply = rig.plugin.answer(turn("Okay.")).await;
        assert!(
            reply.speech.contains("That's the S row set: 5 of 5 right."),
            "{}",
            reply.speech
        );
        // The contrast was passed: one mix-up is forgotten and the line fades.
        assert!(!rig.plugin.shared().profile_line().contains("mixes up"));
        assert!(
            reply.speech.contains("Next: the T row. Say \"next\""),
            "{}",
            reply.speech
        );
    }

    #[tokio::test]
    async fn with_no_row_the_top_confusion_comes_before_the_next_new_row() {
        let rig = rig_scoring(
            Config {
                new_per_day: 20,
                ..Config::default()
            },
            crate::score::fake::Fake::saying("さ"),
        );
        learn_s_row(&rig).await;
        review_s(&rig, 1).await;
        review_s(&rig, 1).await;
        // Nothing is due today; the confused kana is brought back, then the next unstarted row
        // (vowels come first in the pack, then k, ...).
        let out = rig.ok(json!({"action": "start", "focus": "kana"})).await;
        let items = out.split_once("Today:\n").unwrap().1;
        assert!(items.starts_with("す (su)\nあ (a)"), "{items}");
        assert!(
            rig.plugin.note().unwrap().contains("step 1 of 12"),
            "{:?}",
            rig.plugin.note()
        );
        rig.fake.say("す");
        let reply = rig.plugin.answer(turn("Okay.")).await;
        assert!(
            reply.speech.contains("This is 「そ」, this is 「す」."),
            "{}",
            reply.speech
        );
    }

    #[tokio::test]
    async fn words_wait_for_kana_the_learner_can_read() {
        let rig = rig();
        for focus in ["words", "phrases", "conversation"] {
            let out = rig.ok(json!({"action": "start", "focus": focus})).await;
            assert!(out.starts_with("Practice not started"), "{out}");
            assert!(out.contains("japanese start focus=kana"), "{out}");
            assert!(!out.contains("Teaching rules:"), "{out}");
            assert!(!rig.plugin.shared().is_on() && !rig.plugin.shared().has_drill());
        }
        // The kana drill still starts.
        let out = rig.ok(json!({"action": "start", "focus": "kana"})).await;
        assert!(out.contains("Learner: no kana rows known yet"), "{out}");
    }

    #[tokio::test]
    async fn words_use_only_started_kana_and_the_ones_written_in_kana_come_first() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("あ"));
        // The vowels and the k and s rows.
        for kana in "あいうえおかきくけこさしすせそ".chars() {
            rig.ok(json!({"action": "result", "text": kana.to_string(), "correct": true}))
                .await;
        }
        let known = rig.plugin.shared().known_kana();
        let out = rig.ok(json!({"action": "start", "focus": "words"})).await;
        let items = out.split_once("Today:\n").unwrap().1;
        assert!(items.lines().count() > 0);
        let mut seen_kanji = false;
        for line in items.lines() {
            let word = line.split(" (").next().unwrap().split(':').next().unwrap();
            let reading = crate::content::pack().find(word).unwrap().reading.clone();
            assert!(known.reads(&reading), "{line}");
            // Words written in kana (あさ, いえ) never come after one with kanji.
            let in_kana = known.reads(word);
            assert!(!(seen_kanji && in_kana), "{items}");
            seen_kanji |= !in_kana;
        }
        let first = items.lines().next().unwrap();
        assert!(known.reads(first.split(" (").next().unwrap()), "{first}");
    }

    #[tokio::test]
    async fn a_word_shown_tones_down_the_kana_not_started_yet() {
        let rig = rig();
        rig.ok(json!({"action": "result", "text": "あ", "correct": true}))
            .await;
        rig.ok(json!({"action": "show", "text": "あめ"})).await;
        let card = rig.last_card().unwrap();
        let tones: Vec<(&str, Tone)> = card.rows[0]
            .iter()
            .map(|s| (s.text.as_str(), s.tone))
            .collect();
        assert_eq!(tones, [("あ", Tone::Normal), ("め", Tone::Warn)]);
        // With no kana known at all, nothing is toned down.
        let rig = self::rig();
        rig.ok(json!({"action": "show", "text": "あめ"})).await;
        assert_eq!(rig.last_card().unwrap().rows[0][0].tone, Tone::Normal);
    }

    #[tokio::test]
    async fn the_set_card_has_one_dot_per_kana_and_the_row_name() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("か"));
        rig.ok(json!({"action": "start", "focus": "kana", "row": "dakuten-k"}))
            .await;
        let card = rig.last_card().unwrap();
        assert_eq!(card.dots, vec![Tone::Dim; 5]);
        assert!(card.footer.unwrap().starts_with("K row \u{2192} G · 1 of "));
        // The rule, then the first meeting: a pair, big.
        let reply = rig.plugin.answer(turn("Okay.")).await;
        let card = reply.card.unwrap();
        assert_eq!(card.hero.len(), 2);
        assert!(card.hero_arrow);
    }

    #[tokio::test]
    async fn the_learner_preference_is_read_from_the_profile_file() {
        let rig = rig();
        std::fs::write(
            rig.dir.path().join("profile.json"),
            r#"{"known_rows":[],"shapes_before_phrases":false}"#,
        )
        .unwrap();
        let again = reopen(&rig, crate::score::fake::Fake::default());
        assert_eq!(
            again.plugin.shared().profile_line(),
            "Learner: no kana rows known yet."
        );
    }

    /// Finish a review of the five kana of `dakuten-k` (all said right); returns the last reply.
    async fn finish_dakuten_k(rig: &Rig) -> emily_plugin::TurnReply {
        for kana in "がぎぐげご".chars() {
            rig.ok(json!({"action": "result", "text": kana.to_string(), "correct": true}))
                .await;
        }
        rig.ok(json!({"action": "start", "focus": "kana", "row": "dakuten-k"}))
            .await;
        play(rig, &["が", "ぎ", "ぐ", "げ"]).await;
        rig.fake.say("ご");
        rig.plugin.answer(turn("Okay.")).await
    }

    #[tokio::test]
    async fn next_starts_the_row_the_set_named_and_again_practises_the_same_row() {
        let rig = rig_scoring(
            Config {
                new_per_day: 20,
                ..Config::default()
            },
            crate::score::fake::Fake::saying("が"),
        );
        // The learner knows あ to な only in the sense that the m row is not started: the next
        // row in pack order would be み, む, め, も.
        let last = finish_dakuten_k(&rig).await;
        assert!(
            last.speech.contains("Next: S to Z. Say \"next\""),
            "{}",
            last.speech
        );
        assert!(!last.speech.contains("more practice"), "{}", last.speech);
        assert!(rig.plugin.claims(&turn("Next.")));
        let reply = rig.plugin.answer(turn("Next.")).await;
        assert!(
            reply.speech.contains("「さ」 becomes 「ざ」"),
            "{}",
            reply.speech
        );
        // "Again" practises the same row, as review: nothing new.
        let rig = rig_scoring(
            Config {
                new_per_day: 20,
                ..Config::default()
            },
            crate::score::fake::Fake::saying("が"),
        );
        finish_dakuten_k(&rig).await;
        assert!(rig.plugin.claims(&turn("More practice.")));
        let reply = rig.plugin.answer(turn("Again.")).await;
        assert!(
            reply.speech.starts_with("5 to review today."),
            "{}",
            reply.speech
        );
        assert!(!reply.speech.contains("new kana"), "{}", reply.speech);
    }

    #[tokio::test]
    async fn a_rule_step_takes_an_acknowledgement_but_not_a_question_and_noise_repeats_it() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("が"));
        rig.ok(json!({"action": "start", "focus": "kana", "row": "dakuten-k"}))
            .await;
        assert!(rig.plugin.claims(&turn("I understand")));
        assert!(rig.plugin.claims(&turn("Okay, got it")));
        assert!(!rig.plugin.claims(&turn("Why does the mark change it?")));
        // Silence or noise says the rule again, once.
        let reply = rig.plugin.answer(turn("")).await;
        assert!(
            reply.speech.starts_with("Two small marks"),
            "{}",
            reply.speech
        );
        assert_eq!(reply.card.unwrap().title, "New rule");
        let reply = rig.plugin.answer(turn("")).await;
        assert!(
            reply.speech.starts_with("Okay. 「か」 with the marks"),
            "{}",
            reply.speech
        );
        // An acknowledgement moves on at once.
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("が"));
        rig.ok(json!({"action": "start", "focus": "kana", "row": "dakuten-k"}))
            .await;
        let reply = rig.plugin.answer(turn("I understand")).await;
        assert!(
            reply.speech.starts_with("Okay. 「か」 with the marks"),
            "{}",
            reply.speech
        );
    }

    #[tokio::test]
    async fn a_contrast_needs_both_kana_started_and_a_not_due_target_is_not_recorded() {
        // そ is not started: すとそ are not compared.
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("す"));
        for kana in ["さ", "し", "す", "せ"] {
            rig.ok(json!({"action": "result", "text": kana, "correct": true}))
                .await;
        }
        rig.plugin.shared().log_confusion("す", "そ");
        rig.plugin.shared().log_confusion("す", "そ");
        let out = rig.ok(json!({"action": "start", "focus": "kana"})).await;
        let items = out.split_once("Today:\n").unwrap().1;
        assert!(!items.contains("す (su)"), "{items}");
        // With そ started, す comes back for a contrast, though it is not due until tomorrow.
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("す"));
        learn_s_row(&rig).await;
        rig.plugin.shared().log_confusion("す", "そ");
        rig.plugin.shared().log_confusion("す", "そ");
        let before = rig.plugin.shared().entry("す").unwrap();
        let out = rig.ok(json!({"action": "start", "focus": "kana"})).await;
        assert!(out.split_once("Today:\n").unwrap().1.starts_with("す (su)"));
        let reply = rig.plugin.answer(turn("Okay.")).await;
        assert!(
            reply.speech.contains("This is 「そ」, this is 「す」."),
            "{}",
            reply.speech
        );
        // The box and the due day did not move early.
        assert_eq!(rig.plugin.shared().entry("す").unwrap(), before);
    }

    #[tokio::test]
    async fn the_preference_can_be_turned_off_and_then_words_need_no_kana() {
        let rig = rig();
        let held = rig.ok(json!({"action": "start", "focus": "words"})).await;
        assert!(held.starts_with("Practice not started"), "{held}");
        let missing = rig.call(json!({"action": "profile"})).await;
        assert!(missing.is_err());
        let saved = rig
            .ok(json!({"action": "profile", "shapes_before_phrases": false}))
            .await;
        assert!(saved.starts_with("Saved."), "{saved}");
        assert!(!saved.contains("shapes before phrases"), "{saved}");
        let file = std::fs::read_to_string(rig.dir.path().join("profile.json")).unwrap();
        assert!(file.contains("\"shapes_before_phrases\": false"), "{file}");
        let out = rig.ok(json!({"action": "start", "focus": "words"})).await;
        assert!(out.contains("Practice on (words)."), "{out}");
        // And back on.
        rig.ok(json!({"action": "profile", "shapes_before_phrases": true}))
            .await;
        rig.ok(json!({"action": "stop"})).await;
        let out = rig.ok(json!({"action": "start", "focus": "words"})).await;
        assert!(out.starts_with("Practice not started"), "{out}");
        let wording = rig
            .ok(json!({"action": "start", "focus": "conversation"}))
            .await;
        assert!(
            wording.contains("enough words for conversation"),
            "{wording}"
        );
    }

    #[tokio::test]
    async fn again_after_a_set_with_no_row_practises_the_same_kana() {
        let rig = rig_scoring(
            Config {
                new_per_day: 20,
                ..Config::default()
            },
            crate::score::fake::Fake::saying("あ"),
        );
        // あいう are started, so the set is え, お and the k row: two groups, so no row name.
        for kana in ["あ", "い", "う"] {
            rig.ok(json!({"action": "result", "text": kana, "correct": true}))
                .await;
        }
        let out = rig.ok(json!({"action": "start", "focus": "kana"})).await;
        assert!(out.contains("7 new kana today."), "{out}");
        let mut reply = rig.plugin.answer(turn("Skip.")).await;
        for _ in 0..13 {
            reply = rig.plugin.answer(turn("Skip.")).await;
        }
        assert!(reply.speech.contains("That's the set"), "{}", reply.speech);
        let again = rig.plugin.answer(turn("Again.")).await;
        assert!(
            again.speech.starts_with("7 new kana today."),
            "{}",
            again.speech
        );
        assert!(again.speech.contains("「え」"), "{}", again.speech);
    }

    /// A config that lets twenty new items a day in.
    fn roomy() -> Config {
        Config {
            new_per_day: 20,
            ..Config::default()
        }
    }

    /// Play the k row: five new kana, all said right. The set ends.
    async fn finish_k(rig: &Rig) -> emily_plugin::TurnReply {
        rig.ok(json!({"action": "start", "focus": "kana", "row": "k"}))
            .await;
        play(rig, &["か", "き", "く", "く", "き", "か", "け", "こ", "こ"]).await;
        rig.fake.say("け");
        rig.plugin.answer(turn("Okay.")).await
    }

    #[tokio::test]
    async fn a_question_in_the_middle_of_a_drill_does_not_end_it() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("あ"));
        rig.ok(json!({"action": "start", "focus": "kana"})).await;
        // An attempt mixed with a question is the model's turn, and the drill stays where it is.
        let mixed = turn("Ah. Why does it look like that, is that right?");
        assert!(!rig.plugin.claims(&mixed));
        rig.plugin.hear(&mixed);
        rig.ok(json!({"action": "show", "text": "あ", "meaning": "a"}))
            .await;
        assert!(rig.plugin.shared().has_drill());
        let note = rig.plugin.note().unwrap();
        assert!(note.contains("A drill runs by itself: step 1 of"), "{note}");
        assert!(note.contains("never score attempts yourself"), "{note}");
        // Then the next attempt is graded against the same item.
        let reply = rig.plugin.answer(turn("Ah.")).await;
        assert!(
            reply.speech.contains("Next new one: 「い」."),
            "{}",
            reply.speech
        );
        assert_eq!(rig.plugin.listen_policy().unwrap().audio_graded, Some(true));
    }

    #[tokio::test]
    async fn a_clear_ask_for_more_starts_another_local_drill_even_after_other_turns() {
        let rig = rig_scoring(roomy(), crate::score::fake::Fake::saying("か"));
        finish_k(&rig).await;
        assert!(!rig.plugin.shared().has_drill());
        // The learner talks to the model first: a bare "yes" is the model's again.
        rig.plugin.hear(&turn("Tell me about the next row."));
        assert!(!rig.plugin.claims(&turn("Yes.")));
        // But a clear ask for more or another one starts the next set here, at no token cost.
        for text in ["More.", "Another one please", "Next set", "More words"] {
            assert!(rig.plugin.claims(&turn(text)), "{text}");
        }
        assert!(!rig.plugin.claims(&turn("Why is it like that?")));
        let reply = rig.plugin.answer(turn("Another one please")).await;
        assert!(
            reply.speech.contains("5 new kana today. New one: 「さ」."),
            "{}",
            reply.speech
        );
        assert!(rig.plugin.shared().has_drill());
        // Taken once, it is gone.
        rig.ok(json!({"action": "stop_drill"})).await;
        assert!(!rig.plugin.claims(&turn("More.")));
        // The model is told what to do when it is asked instead.
        let rig = rig_scoring(roomy(), crate::score::fake::Fake::saying("か"));
        finish_k(&rig).await;
        let note = rig.plugin.note().unwrap();
        assert!(note.contains("call japanese start"), "{note}");
    }

    #[tokio::test]
    async fn a_set_that_was_not_mostly_right_is_practised_again_before_the_next_one() {
        let rig = rig_scoring(roomy(), crate::score::fake::Fake::saying("か"));
        rig.ok(json!({"action": "start", "focus": "kana", "row": "k"}))
            .await;
        // Meet five, recall two right, skip the other three: 2 of 5.
        play(&rig, &["か", "き", "く", "く", "き"]).await;
        rig.plugin.answer(turn("Skip.")).await;
        play(&rig, &["け", "こ"]).await;
        rig.plugin.answer(turn("Skip.")).await;
        let reply = rig.plugin.answer(turn("Skip.")).await;
        assert!(reply.speech.contains("2 of 5 right"), "{}", reply.speech);
        assert!(!reply.speech.contains("Next:"), "{}", reply.speech);
        assert!(
            reply.speech.contains("go over this set once more"),
            "{}",
            reply.speech
        );
        // "Next" practises the same row again, not the S row.
        let again = rig.plugin.answer(turn("Next.")).await;
        assert!(
            again.speech.contains("to review today."),
            "{}",
            again.speech
        );
        assert!(!again.speech.contains("「さ」"), "{}", again.speech);
        // A good set offers the next one.
        let rig = rig_scoring(roomy(), crate::score::fake::Fake::saying("か"));
        let last = finish_k(&rig).await;
        assert!(
            last.speech.contains("Next: S to Z") || last.speech.contains("Next: the S row"),
            "{}",
            last.speech
        );
    }

    #[tokio::test]
    async fn kana_stop_at_new_per_day_unless_the_learner_names_a_row() {
        // Five a day: after one row nothing more is started on its own.
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("か"));
        let last = finish_k(&rig).await;
        assert!(last.speech.contains("5 of 5 right"), "{}", last.speech);
        let more = rig.plugin.answer(turn("More.")).await;
        assert_eq!(more.speech, "That's all for today.");
        // A row they ask for by name is still taught.
        let out = rig
            .ok(json!({"action": "start", "focus": "kana", "row": "s"}))
            .await;
        assert!(out.contains("5 new kana today. New one: 「さ」."), "{out}");
        // A smaller cap cuts the first row.
        let rig = rig_with(Config {
            new_per_day: 3,
            ..Config::default()
        });
        let out = rig.ok(json!({"action": "start", "focus": "kana"})).await;
        let items = out.split_once("Today:\n").unwrap().1;
        assert_eq!(items, "あ (a)\nい (i)\nう (u)");
    }

    #[tokio::test]
    async fn with_nothing_new_a_second_start_says_what_is_due_instead_of_repeating_it() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("あ"));
        // Day 1: five kana, due on day 2. Day 2: five new ones fill the day's allowance.
        for kana in ["あ", "い", "う", "え", "お"] {
            rig.ok(json!({"action": "result", "text": kana, "correct": true}))
                .await;
        }
        rig.day.store(2, std::sync::atomic::Ordering::SeqCst);
        for kana in ["か", "き", "く", "け", "こ"] {
            rig.ok(json!({"action": "result", "text": kana, "correct": true}))
                .await;
        }
        // The first start of the day reviews what is due; skipping everything records nothing.
        let out = rig.ok(json!({"action": "start", "focus": "kana"})).await;
        assert!(out.contains("5 to review today."), "{out}");
        for _ in 0..5 {
            rig.plugin.answer(turn("Skip.")).await;
        }
        assert!(!rig.plugin.shared().has_drill());
        // The same five are still due and nothing is new: say so, start nothing.
        let out = rig.ok(json!({"action": "start", "focus": "kana"})).await;
        assert!(out.contains("Nothing new today; 5 are due."), "{out}");
        assert!(
            !out.contains("Teaching rules:\n1."),
            "the rules went out already: {out}"
        );
        assert!(!rig.plugin.shared().has_drill());
        // "More" reviews them, and the next start is not held back by this.
        assert!(rig.plugin.claims(&turn("More.")));
        let reply = rig.plugin.answer(turn("More.")).await;
        assert!(
            reply.speech.starts_with("5 to review today."),
            "{}",
            reply.speech
        );
    }

    #[tokio::test]
    async fn the_teaching_rules_are_sent_once_per_conversation() {
        let rig = rig();
        let first = rig.ok(json!({"action": "start", "focus": "kana"})).await;
        assert!(
            first.starts_with("Teaching rules:\n1. You are a patient tutor"),
            "{first}"
        );
        rig.ok(json!({"action": "stop"})).await;
        // The same conversation: a short pointer, not the rules again.
        let second = rig
            .ok(json!({"action": "start", "focus": "kana", "row": "k"}))
            .await;
        assert!(
            second.starts_with("Teaching rules: as sent earlier in this conversation."),
            "{second}"
        );
        assert!(!second.contains("patient tutor"), "{second}");
        assert!(second.contains("Practice on (kana)."), "{second}");
        assert!(
            second.len() < first.len() - 1_500,
            "{} vs {}",
            second.len(),
            first.len()
        );
        // A new conversation sends them again.
        rig.plugin.session_ended();
        let third = rig.ok(json!({"action": "start", "focus": "kana"})).await;
        assert!(
            third.starts_with("Teaching rules:\n1. You are a patient tutor"),
            "{third}"
        );
    }

    #[tokio::test]
    async fn saying_it_was_right_takes_the_miss_back_and_counts_it() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("さ"));
        learn_s_row(&rig).await;
        rig.ok(json!({"action": "start", "focus": "kana", "row": "s"}))
            .await;
        // Nothing to take back yet: still answered here, not by the model.
        assert!(rig.plugin.claims(&turn("I said it right.")));
        let none = rig.plugin.answer(turn("I said it right.")).await;
        assert!(
            none.speech.starts_with("I have nothing to take back."),
            "{}",
            none.speech
        );
        play(&rig, &["さ", "し"]).await;
        rig.fake.say("そ");
        let miss = rig.plugin.answer(turn("そ")).await;
        assert!(
            miss.speech.starts_with("Not quite. It's 「す」."),
            "{}",
            miss.speech
        );
        let entry = rig.plugin.shared().entry("す").unwrap();
        assert_eq!((entry.correct, entry.wrong), (1, 1));
        // The learner says the scorer was wrong: the miss is undone and counted right.
        assert!(rig.plugin.claims(&turn("No, I said it right.")));
        let reply = rig.plugin.answer(turn("No, I said it right.")).await;
        assert!(
            reply.speech.starts_with("Okay, counted as right."),
            "{}",
            reply.speech
        );
        let entry = rig.plugin.shared().entry("す").unwrap();
        assert_eq!((entry.correct, entry.wrong), (2, 0), "{entry:?}");
        assert!(
            rig.plugin
                .note()
                .unwrap()
                .contains("Today: 3 done, 3 correct")
        );
        // The saved progress agrees, and there is nothing left to take back.
        let saved = std::fs::read_to_string(rig.dir.path().join("progress.json")).unwrap();
        assert!(saved.contains("\"wrong\": 0"), "{saved}");
        assert!(rig.plugin.claims(&turn("I said it right.")));
        let again = rig.plugin.answer(turn("I said it right.")).await;
        assert!(
            again.speech.starts_with("I have nothing to take back."),
            "{}",
            again.speech
        );
        let entry = rig.plugin.shared().entry("す").unwrap();
        assert_eq!(
            (entry.correct, entry.wrong),
            (2, 0),
            "no second record: {entry:?}"
        );
    }

    #[tokio::test]
    async fn any_mix_up_heard_three_times_gets_a_contrast_step() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("ぬ"));
        rig.know_kana();
        let shared = rig.plugin.shared();
        // ぬ and め are no usual pair: two mix-ups are not enough.
        shared.log_confusion("ぬ", "め");
        shared.log_confusion("ぬ", "め");
        rig.ok(json!({"action": "start", "focus": "kana", "row": "n"}))
            .await;
        assert!(rig.plugin.note().unwrap().contains("step 1 of 5"));
        // The third makes it a habit.
        rig.plugin.shared().log_confusion("ぬ", "め");
        rig.ok(json!({"action": "stop_drill"})).await;
        rig.ok(json!({"action": "start", "focus": "kana", "row": "n"}))
            .await;
        assert!(rig.plugin.note().unwrap().contains("step 1 of 6"));
    }

    /// A tool context for user turn `turn`.
    fn ctx_at(turn: u64) -> ToolContext {
        ToolContext {
            user_turn: turn,
            ..ctx()
        }
    }

    /// The setup of "nothing new today": five kana due, five new ones taken today, a drill that
    /// skipped everything. Returns the rig.
    async fn nothing_new_rig() -> Rig {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("あ"));
        for kana in ["あ", "い", "う", "え", "お"] {
            rig.ok(json!({"action": "result", "text": kana, "correct": true}))
                .await;
        }
        rig.day.store(2, std::sync::atomic::Ordering::SeqCst);
        for kana in ["か", "き", "く", "け", "こ"] {
            rig.ok(json!({"action": "result", "text": kana, "correct": true}))
                .await;
        }
        rig.ok(json!({"action": "start", "focus": "kana"})).await;
        for _ in 0..5 {
            rig.plugin.answer(turn("Skip.")).await;
        }
        rig
    }

    #[tokio::test]
    async fn the_rules_go_out_again_after_a_while_and_with_nothing_new() {
        let rig = nothing_new_rig().await;
        // Nothing new: it still carries the rules (here a pointer, they went out a moment ago).
        let out = rig.ok(json!({"action": "start", "focus": "kana"})).await;
        assert!(out.starts_with("Teaching rules: as sent earlier"), "{out}");
        assert!(out.contains("Nothing new today; 5 are due."), "{out}");
        // A new conversation has no rules yet: this one sends them in full.
        rig.plugin.session_ended();
        let out = rig.ok(json!({"action": "start", "focus": "kana"})).await;
        assert!(
            out.starts_with("Teaching rules:\n1. You are a patient tutor"),
            "{out}"
        );
        assert!(out.contains("Nothing new today; 5 are due."), "{out}");
        // Many turns later the old tool result may have been shortened: sent again.
        let shared = rig.plugin.shared();
        assert!(!shared.rules_needed(5));
        assert!(!shared.rules_needed(crate::session::RULES_AGAIN_AFTER - 1));
        assert!(shared.rules_needed(crate::session::RULES_AGAIN_AFTER));
        assert!(!shared.rules_needed(crate::session::RULES_AGAIN_AFTER + 1));
        assert!(shared.rules_needed(2 * crate::session::RULES_AGAIN_AFTER));
        // The tool passes the user turn along.
        let later = rig
            .tool
            .call(
                json!({"action": "start", "focus": "kana"}),
                &ctx_at(10 * crate::session::RULES_AGAIN_AFTER),
            )
            .await
            .unwrap();
        assert!(later.starts_with("Teaching rules:\n1."), "{later}");
    }

    #[tokio::test]
    async fn a_second_start_after_nothing_new_starts_the_review() {
        let rig = nothing_new_rig().await;
        let out = rig.ok(json!({"action": "start", "focus": "kana"})).await;
        assert!(out.contains("Nothing new today; 5 are due."), "{out}");
        assert!(out.contains("call japanese start again"), "{out}");
        assert!(!rig.plugin.shared().has_drill());
        // The model was asked by the learner ("sure, review them"): it calls start again.
        let out = rig.ok(json!({"action": "start", "focus": "kana"})).await;
        assert!(out.contains("5 to review today."), "{out}");
        assert!(rig.plugin.shared().has_drill());
        // The note after the first start did not say something else.
        assert!(!out.contains("do not call start"), "{out}");
    }

    #[tokio::test]
    async fn the_model_cannot_record_results_while_a_drill_grades_by_itself() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("あ"));
        rig.ok(json!({"action": "start", "focus": "kana"})).await;
        let error = rig
            .call(json!({"action": "result", "text": "あ", "correct": true}))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("do not call result"), "{error}");
        assert_eq!(rig.plugin.shared().entry("あ"), None);
        // Without a drill it is accepted, as before.
        rig.ok(json!({"action": "stop_drill"})).await;
        rig.ok(json!({"action": "result", "text": "あ", "correct": true}))
            .await;
        assert!(rig.plugin.shared().entry("あ").is_some());
    }

    #[tokio::test]
    async fn the_end_of_a_set_does_not_offer_what_the_daily_limit_refuses() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("か"));
        let last = finish_k(&rig).await;
        assert!(!last.speech.contains("Next:"), "{}", last.speech);
        assert!(
            last.speech.contains("all the new kana for today"),
            "{}",
            last.speech
        );
        // And "more" says the same thing, so what was promised is what happens.
        let more = rig.plugin.answer(turn("More.")).await;
        assert_eq!(more.speech, "That's all for today.");
        // With room the next one is offered, as before.
        let rig = rig_scoring(roomy(), crate::score::fake::Fake::saying("か"));
        let last = finish_k(&rig).await;
        assert!(
            last.speech.contains("Next: S to Z") || last.speech.contains("Next: the S row"),
            "{}",
            last.speech
        );
    }

    #[tokio::test]
    async fn a_turn_taken_back_also_takes_back_the_miss_that_could_be_disputed() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("さ"));
        learn_s_row(&rig).await;
        rig.ok(json!({"action": "start", "focus": "kana", "row": "s"}))
            .await;
        play(&rig, &["さ", "し"]).await;
        rig.fake.say("そ");
        rig.plugin.answer(turn("そ")).await;
        assert_eq!(rig.plugin.shared().entry("す").unwrap().wrong, 1);
        // The user carried on before the reply was heard: the miss was never said.
        rig.plugin.turn_taken_back();
        assert_eq!(rig.plugin.shared().entry("す").unwrap().wrong, 0);
        // Nothing left to dispute, and no second record.
        let reply = rig.plugin.answer(turn("I said it right.")).await;
        assert!(
            reply.speech.starts_with("I have nothing to take back."),
            "{}",
            reply.speech
        );
        let entry = rig.plugin.shared().entry("す").unwrap();
        assert_eq!((entry.correct, entry.wrong), (1, 0), "{entry:?}");
    }

    #[tokio::test]
    async fn again_after_a_set_where_nothing_was_practised_teaches_it_as_before() {
        let rig = rig_scoring(roomy(), crate::score::fake::Fake::saying("か"));
        rig.ok(json!({"action": "start", "focus": "kana", "row": "k"}))
            .await;
        let mut reply = rig.plugin.answer(turn("Skip.")).await;
        while rig.plugin.shared().has_drill() {
            reply = rig.plugin.answer(turn("Skip.")).await;
        }
        assert!(reply.speech.contains("0 of 5 right"), "{}", reply.speech);
        // Nothing was started, so there is nothing to review: the set comes round again.
        let again = rig.plugin.answer(turn("Again.")).await;
        assert!(
            again
                .speech
                .starts_with("5 new kana today. New one: 「か」."),
            "{}",
            again.speech
        );
    }

    #[tokio::test]
    async fn the_finished_note_is_said_once() {
        let rig = rig_scoring(roomy(), crate::score::fake::Fake::saying("か"));
        finish_k(&rig).await;
        let first = rig.plugin.note().unwrap();
        assert!(first.contains("The drill ended."), "{first}");
        let second = rig.plugin.note().unwrap();
        assert!(!second.contains("The drill ended."), "{second}");
        // "More" still works afterwards.
        assert!(rig.plugin.claims(&turn("More.")));
    }

    #[tokio::test]
    async fn a_dispute_after_the_set_ended_can_make_it_a_passed_set() {
        let rig = rig_scoring(roomy(), crate::score::fake::Fake::saying("や"));
        for kana in ["や", "ゆ", "よ"] {
            rig.ok(json!({"action": "result", "text": kana, "correct": true}))
                .await;
        }
        rig.ok(json!({"action": "start", "focus": "kana", "row": "y"}))
            .await;
        play(&rig, &["や", "ゆ"]).await;
        // よ is said wrong until the set ends: 2 of 3 is not a pass.
        rig.fake.say("お");
        let mut reply = rig.plugin.answer(turn("お")).await;
        assert!(reply.speech.starts_with("Not quite."), "{}", reply.speech);
        while rig.plugin.shared().has_drill() {
            reply = rig.plugin.answer(turn("お")).await;
        }
        assert!(reply.speech.contains("2 of 3 right"), "{}", reply.speech);
        assert!(
            reply.speech.contains("go over this set once more"),
            "{}",
            reply.speech
        );
        // The learner says it was right: 3 of 3, a passed set.
        let reply = rig.plugin.answer(turn("I said it right.")).await;
        assert!(
            reply.speech.contains("That makes 3 of 3 right."),
            "{}",
            reply.speech
        );
        let entry = rig.plugin.shared().entry("よ").unwrap();
        assert_eq!((entry.correct, entry.wrong), (2, 0), "{entry:?}");
        // So "next" goes on to the next row instead of repeating this one.
        let next = rig.plugin.answer(turn("Next.")).await;
        assert!(!next.speech.contains("to review today."), "{}", next.speech);
    }

    #[test]
    fn the_tutor_checks_in_only_when_five_reviews_are_due_and_none_were_done_today() {
        let r = rig();
        assert_eq!(r.plugin.check_in(), None, "nothing is due yet");
        let shared = r.plugin.shared();
        // Day 1: five words answered, due again tomorrow (box 1 is one day).
        for key in ["a", "b", "c", "d", "e"] {
            shared.answer_for_tests(key, false);
        }
        assert_eq!(r.plugin.check_in(), None, "practised today");
        r.day.store(2, std::sync::atomic::Ordering::SeqCst);
        let check = r.plugin.check_in().expect("five are due on day 2");
        assert_eq!(check.kind, "tutor_due");
        assert_eq!(
            check.text,
            "You have 5 Japanese reviews waiting. Want a quick practice?"
        );
        assert!(check.text.is_ascii(), "English only");
        // Practising one of them today ends the check-in for the day.
        shared.answer_for_tests("a", true);
        assert_eq!(r.plugin.check_in(), None);
        // Fewer than five due: nothing.
        r.day.store(9, std::sync::atomic::Ordering::SeqCst);
        let r2 = rig();
        r2.day.store(1, std::sync::atomic::Ordering::SeqCst);
        for key in ["a", "b", "c", "d"] {
            r2.plugin.shared().answer_for_tests(key, false);
        }
        r2.day.store(3, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(r2.plugin.check_in(), None);
    }

    fn katakana_rig() -> Rig {
        rig_scoring(
            Config {
                new_per_day: 20,
                ..Config::default()
            },
            crate::score::fake::Fake::saying("あ"),
        )
    }

    #[tokio::test]
    async fn the_tool_takes_a_script_and_katakana_is_taught_like_hiragana() {
        let spec = rig().tool.spec();
        assert_eq!(
            spec.input_schema["properties"]["script"]["enum"],
            json!(["hiragana", "katakana"])
        );
        assert!(TEACHING_RULES.contains("script=katakana"));
        let rig = katakana_rig();
        let out = rig
            .ok(json!({"action": "start", "focus": "kana", "script": "katakana"}))
            .await;
        assert!(out.contains("5 new kana today. New one: 「ア」."), "{out}");
        assert!(
            out.ends_with("ア (a)\nイ (i)\nウ (u)\nエ (e)\nオ (o)"),
            "{out}"
        );
        assert_eq!(rig.last_card().unwrap().title, "New kana");
        // The scorer is given what it knows: the hiragana reading.
        let drill = rig.plugin.shared().drill_opening().unwrap();
        assert_eq!(drill.1.hero[0].text, "ア");
        play(
            &rig,
            &["あ", "い", "う", "う", "い", "あ", "え", "お", "お"],
        )
        .await;
        rig.fake.say("え");
        let end = rig.plugin.answer(turn("Okay.")).await;
        assert!(
            end.speech.contains(
                "That's the katakana Vowels set: 5 of 5 right. Next: the katakana K row."
            ),
            "{}",
            end.speech
        );
        // Saved under the katakana keys only.
        let shared = rig.plugin.shared();
        assert!(shared.entry("ア").is_some() && shared.entry("オ").is_some());
        assert!(shared.entry("あ").is_none() && shared.entry("お").is_none());
        // "next" goes on in katakana.
        let reply = rig.plugin.answer(turn("Next.")).await;
        assert!(
            reply.speech.contains("5 new kana today. New one: 「カ」."),
            "{}",
            reply.speech
        );
        assert!(
            rig.plugin.note().unwrap().contains("row kata-k)"),
            "{:?}",
            rig.plugin.note()
        );
        assert_eq!(
            rig.plugin.shared().profile_line(),
            "Learner: knows katakana rows vowels; shapes before phrases."
        );
    }

    #[tokio::test]
    async fn once_hiragana_is_started_a_plain_start_goes_on_with_katakana() {
        let rig = katakana_rig();
        // Hiragana first: a plain start teaches the first unstarted hiragana row.
        let first = rig.ok(json!({"action": "start", "focus": "kana"})).await;
        assert!(first.contains("New one: 「あ」."), "{first}");
        rig.ok(json!({"action": "stop_drill"})).await;
        rig.know_kana();
        let out = rig.ok(json!({"action": "start", "focus": "kana"})).await;
        assert!(out.contains("5 new kana today. New one: 「ア」."), "{out}");
        // Asking for hiragana by name keeps to hiragana, which has nothing new left.
        let hira = rig
            .ok(json!({"action": "start", "focus": "kana", "script": "hiragana"}))
            .await;
        assert!(
            hira.contains("Nothing is due and no new items are left today."),
            "{hira}"
        );
    }

    #[tokio::test]
    async fn a_katakana_row_is_named_with_the_script_and_the_long_mark_is_katakana_only() {
        let rig = katakana_rig();
        let out = rig
            .ok(json!({"action": "start", "focus": "kana", "row": "k", "script": "katakana"}))
            .await;
        assert!(
            out.ends_with("カ (ka)\nキ (ki)\nク (ku)\nケ (ke)\nコ (ko)"),
            "{out}"
        );
        assert!(rig.plugin.note().unwrap().contains("row kata-k"));
        // The hiragana row of the same name is another drill.
        let hira = rig
            .ok(json!({"action": "start", "focus": "kana", "row": "k"}))
            .await;
        assert!(
            hira.ends_with("か (ka)\nき (ki)\nく (ku)\nけ (ke)\nこ (ko)"),
            "{hira}"
        );
        let long = rig
            .ok(json!({"action": "start", "focus": "kana", "row": "long", "script": "katakana"}))
            .await;
        assert!(
            long.contains(
                "New one: 「カー」. The dash holds the vowel twice as long. Say 「カー」."
            ),
            "{long}"
        );
        assert!(
            long.ends_with("カー (kaa)\nミー (mii)\nルー (ruu)"),
            "{long}"
        );
        // The scorer reads the dash as a long vowel: kaa, held, is right; short is not.
        rig.fake.say("かー");
        let reply = rig.plugin.answer(turn("Okay.")).await;
        assert!(
            reply.speech.contains("Next new one: 「ミー」."),
            "{}",
            reply.speech
        );
        for (input, message) in [
            (
                json!({"action": "start", "focus": "kana", "row": "long"}),
                "add script=katakana",
            ),
            (
                json!({"action": "start", "focus": "kana", "script": "kanji"}),
                "hiragana or katakana",
            ),
            (
                json!({"action": "start", "focus": "words", "script": "katakana"}),
                "only for focus kana",
            ),
        ] {
            let error = rig.call(input).await.unwrap_err().to_string();
            assert!(error.contains(message), "{error}");
        }
    }

    #[tokio::test]
    async fn a_katakana_look_alike_mix_up_brings_a_side_by_side_step() {
        let rig = katakana_rig();
        let shared = rig.plugin.shared();
        shared.answer_for_tests("シ", true);
        shared.answer_for_tests("ツ", true);
        shared.log_confusion("ツ", "シ");
        shared.log_confusion("ツ", "シ");
        rig.day.store(2, std::sync::atomic::Ordering::SeqCst);
        rig.ok(json!({"action": "start", "focus": "kana", "script": "katakana"}))
            .await;
        rig.fake.say("し");
        rig.plugin.answer(turn("Okay.")).await;
        rig.fake.say("つ");
        let reply = rig.plugin.answer(turn("Okay.")).await;
        assert!(
            reply
                .speech
                .contains("A quick comparison. This is 「シ」, this is 「ツ」. Say 「ツ」."),
            "{}",
            reply.speech
        );
    }

    fn tuning_rig() -> Rig {
        rig_scoring(
            Config {
                new_per_day: 20,
                ..Config::default()
            },
            crate::score::fake::Fake::saying("か"),
        )
    }

    /// The tuning file holds kana keys and numbers only.
    fn assert_numbers_only(path: &std::path::Path) {
        let value: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert!(value["version"].is_number());
        for (key, pair) in value["pairs"].as_object().unwrap() {
            let (a, b) = key.split_once('>').unwrap();
            assert!(
                a.chars()
                    .chain(b.chars())
                    .all(|c| ('ぁ'..='ゖ').contains(&c)),
                "{key}"
            );
            for (field, v) in pair.as_object().unwrap() {
                let numbers = match field.as_str() {
                    "own" | "rival_side" => v.as_array().unwrap().iter().all(Value::is_number),
                    "bump" | "clean" => v.is_number(),
                    _ => false,
                };
                assert!(numbers, "{key}.{field}");
            }
        }
    }

    #[tokio::test]
    async fn i_said_it_right_eases_that_pair_and_the_same_take_passes_afterwards() {
        let rig = tuning_rig();
        let file = rig.dir.path().join("tuning.json");
        // か heard 5.5 away from あ: just over the margin of 5. One dispute eases it by 2, to 3.5.
        rig.fake.near("か", "あ", 5.5);
        rig.ok(json!({"action": "start", "focus": "kana", "row": "k"}))
            .await;
        let miss = rig.plugin.answer(turn("か")).await;
        assert!(
            miss.speech.contains("that sounded like 「あ」, not 「か」"),
            "{}",
            miss.speech
        );
        assert!(rig.plugin.claims(&turn("I said it right.")));
        let reply = rig.plugin.answer(turn("I said it right.")).await;
        assert!(
            reply
                .speech
                .starts_with("Okay, counted as right. I'll listen more carefully for that one."),
            "{}",
            reply.speech
        );
        assert_eq!(
            rig.ok(json!({"action": "tuning", "mode": "status"})).await,
            "Voice tuning: 1 sound eased (か)."
        );
        assert_numbers_only(&file);
        // The rest of the group, then か again in recall: the same take now passes.
        play(&rig, &["き", "く", "く", "き"]).await;
        rig.fake.say("か");
        rig.plugin.answer(turn("か")).await;
        let entry = rig.plugin.shared().entry("か").unwrap();
        assert_eq!((entry.correct, entry.wrong), (1, 0));
    }

    #[tokio::test]
    async fn a_taken_back_dispute_takes_the_tuning_back_too() {
        let rig = tuning_rig();
        let file = rig.dir.path().join("tuning.json");
        rig.fake.near("か", "あ", 5.5);
        rig.ok(json!({"action": "start", "focus": "kana", "row": "k"}))
            .await;
        rig.plugin.answer(turn("か")).await;
        rig.plugin.answer(turn("I said it right.")).await;
        assert!(file.exists());
        rig.plugin.turn_taken_back();
        assert_eq!(
            rig.ok(json!({"action": "tuning", "mode": "status"})).await,
            "Voice tuning: no sounds eased."
        );
        assert!(!file.exists(), "an empty tuning leaves no file");
    }

    #[tokio::test]
    async fn the_voice_check_is_offered_once_after_the_second_dispute() {
        let rig = tuning_rig();
        rig.fake.near("か", "あ", 5.5);
        rig.fake.near("き", "あ", 5.5);
        rig.fake.near("く", "あ", 5.5);
        rig.ok(json!({"action": "start", "focus": "kana", "row": "k"}))
            .await;
        rig.plugin.answer(turn("か")).await;
        let first = rig.plugin.answer(turn("I said it right.")).await;
        assert!(!first.speech.contains("voice check"), "{}", first.speech);
        rig.fake.say("き");
        rig.plugin.answer(turn("き")).await;
        let second = rig.plugin.answer(turn("I said it right.")).await;
        assert!(
            second.speech.contains(
                "I may be mishearing your voice. Want a one-minute voice check? I keep only numbers, never recordings."
            ),
            "{}",
            second.speech
        );
        assert!(rig.plugin.note().unwrap().contains("tuning mode=calibrate"));
        // Not offered again.
        rig.fake.say("く");
        rig.plugin.answer(turn("く")).await;
        let third = rig.plugin.answer(turn("I said it right.")).await;
        assert!(!third.speech.contains("voice check"), "{}", third.speech);
    }

    #[tokio::test]
    async fn the_voice_check_asks_ungraded_takes_and_keeps_only_numbers() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("あ"));
        let file = rig.dir.path().join("tuning.json");
        let shared = rig.plugin.shared();
        // が was started and missed once: three takes of it follow the vowels. Said right, but a
        // bare あ comes 14 close; the vowel takes show あ is clearly itself.
        shared.answer_for_tests("が", false);
        rig.fake.near("が", "あ", 14.0);
        rig.fake.near("あ", "が", -30.0);
        let out = rig
            .ok(json!({"action": "tuning", "mode": "calibrate"}))
            .await;
        assert!(out.contains("Say each one after me. 「あ」."), "{out}");
        assert_eq!(rig.last_card().unwrap().title, "Voice check");
        assert!(rig.plugin.expects_short_answer());
        assert_eq!(rig.plugin.listen_policy().unwrap().audio_graded, Some(true));
        assert!(
            rig.plugin
                .note()
                .unwrap()
                .contains("voice check runs by itself")
        );
        // "stop" is for the model, the kana and "skip" are for the check.
        assert!(!rig.plugin.claims(&turn("Stop.")));
        let mut last = None;
        for kana in [
            "あ", "い", "う", "え", "お", "あ", "い", "う", "え", "お", "が", "が", "が",
        ] {
            rig.fake.say(kana);
            assert!(rig.plugin.claims(&turn("Okay.")));
            last = Some(rig.plugin.answer(turn("Okay.")).await);
        }
        let end = last.unwrap().speech;
        assert!(
            end.starts_with("Got it. Done. I'll go easier on 「が」."),
            "{end}"
        );
        assert!(!rig.plugin.expects_short_answer());
        assert_eq!(
            rig.ok(json!({"action": "tuning", "mode": "status"})).await,
            "Voice tuning: 1 sound eased (が)."
        );
        assert_numbers_only(&file);
        // Nothing was graded or recorded.
        let entry = shared.entry("が").unwrap();
        assert_eq!((entry.correct, entry.wrong), (0, 1));
        assert!(shared.entry("あ").is_none());
        // Forgetting it takes the file with it, by words or by the tool.
        assert!(rig.plugin.claims(&turn("Reset my voice tuning.")));
        let reset = rig.plugin.answer(turn("Reset my voice tuning.")).await;
        assert_eq!(reset.speech, "Done, I've forgotten your voice tuning.");
        assert!(!file.exists());
        let tool = rig.ok(json!({"action": "tuning", "mode": "reset"})).await;
        assert!(tool.contains("Done, I've forgotten your voice tuning."));
        assert!(rig.call(json!({"action": "tuning"})).await.is_err());
    }

    #[tokio::test]
    async fn a_voice_check_waits_for_the_drill_and_skips_what_it_cannot_hear() {
        let rig = tuning_rig();
        rig.ok(json!({"action": "start", "focus": "kana", "row": "k"}))
            .await;
        assert!(rig.plugin.claims(&turn("Let's do a voice check")));
        let begin = rig.plugin.answer(turn("Let's do a voice check")).await;
        assert!(
            begin.speech.starts_with("Say each one after me. 「あ」."),
            "{}",
            begin.speech
        );
        assert!(!rig.plugin.shared().has_drill(), "the drill waits");
        // Silence twice: the take is left out. A command moves on.
        rig.fake.say("");
        let again = rig.plugin.answer(turn("Okay.")).await;
        assert_eq!(again.speech, "I didn't catch that. 「あ」.");
        let next = rig.plugin.answer(turn("Okay.")).await;
        assert!(
            next.speech.starts_with("I didn't catch that. 「い」."),
            "{}",
            next.speech
        );
        let skip = rig.plugin.answer(turn("Skip.")).await;
        assert_eq!(skip.speech, "「う」.");
        // Stopping the check gives the drill back: it was only waiting.
        let stopped = rig.ok(json!({"action": "stop_drill"})).await;
        assert!(
            stopped.starts_with("Voice check stopped; practice is still on."),
            "{stopped}"
        );
        assert!(rig.plugin.shared().has_drill());
        assert_eq!(rig.plugin.listen_policy().unwrap().audio_graded, Some(true));
    }

    #[test]
    fn without_the_model_the_voice_check_says_so() {
        let rig = rig();
        let out =
            futures::executor::block_on(rig.call(json!({"action": "tuning", "mode": "calibrate"})));
        assert!(out.unwrap().contains("needs the pronunciation model"));
    }

    #[tokio::test]
    async fn short_answers_and_fixed_sentences_are_told_to_the_app() {
        let rig = tuning_rig();
        assert!(!rig.plugin.expects_short_answer());
        rig.ok(json!({"action": "start", "focus": "kana", "row": "dakuten-k"}))
            .await;
        // The rule step is listened to, not a short answer; the meeting after it is.
        assert_eq!(
            rig.plugin.shared().drill_opening().unwrap().1.title,
            "New rule"
        );
        assert!(!rig.plugin.expects_short_answer());
        rig.fake.say("が");
        rig.plugin.answer(turn("Okay.")).await;
        assert!(rig.plugin.expects_short_answer());
        rig.ok(json!({"action": "stop_drill"})).await;
        assert!(!rig.plugin.expects_short_answer());
        // The fixed sentences: whole sentences, no kana, no numbers, once each.
        let lines = rig.plugin.fixed_speech();
        assert!(lines.len() > 20);
        let mut seen = std::collections::HashSet::new();
        for line in &lines {
            assert!(seen.insert(line.clone()), "{line} twice");
            assert!(line.ends_with(['.', '?', '!']), "{line}");
            assert!(
                !line.chars().any(|c| c.is_ascii_digit() || c > '\u{2fff}'),
                "{line}"
            );
        }
        assert!(lines.contains(&"Not quite.".to_owned()) && lines.contains(&"Say it.".to_owned()));
        // Without the scorer there is no drill and nothing to prepare.
        assert!(rig_with(Config::default()).plugin.fixed_speech().is_empty());
    }

    #[tokio::test]
    async fn every_fixed_sentence_is_said_as_it_is_listed() {
        let rig = tuning_rig();
        let lines = rig.plugin.fixed_speech();
        let mut said = String::new();
        let mut take = |text: &str| said.push_str(&format!(" {text}"));
        let out = rig
            .ok(json!({"action": "start", "focus": "kana", "row": "k"}))
            .await;
        take(&out);
        // Right, wrong, skipped, not heard, grey: speech of every kind.
        for heard in ["か", "き", "", "く", "え", "お", "け"] {
            rig.fake.say(heard);
            // Nothing heard is only an attempt when the transcript is Japanese.
            let text = if heard.is_empty() { "く" } else { "Okay." };
            take(&rig.plugin.answer(turn(text)).await.speech);
        }
        take(&rig.plugin.answer(turn("Skip.")).await.speech);
        take(&rig.plugin.answer(turn("I don't know.")).await.speech);
        for line in [
            "Not quite.",
            "Say it.",
            "Okay, skipping that one.",
            "Now without my help: read each one aloud.",
            "I didn't catch that.",
        ] {
            assert!(lines.iter().any(|l| l == line), "{line} is not listed");
            assert!(said.contains(line), "{line} was not said: {said}");
        }
    }

    /// The voice check was offered after two disputes; returns the rig with the drill running.
    async fn offered() -> Rig {
        let rig = tuning_rig();
        rig.fake.near("か", "あ", 5.5);
        rig.fake.near("き", "あ", 5.5);
        rig.ok(json!({"action": "start", "focus": "kana", "row": "k"}))
            .await;
        rig.plugin.answer(turn("か")).await;
        rig.plugin.answer(turn("I said it right.")).await;
        rig.fake.say("き");
        rig.plugin.answer(turn("き")).await;
        let second = rig.plugin.answer(turn("I said it right.")).await;
        assert!(second.speech.contains("voice check?"), "{}", second.speech);
        rig
    }

    #[tokio::test]
    async fn the_offer_is_accepted_with_a_yes_and_declined_with_no_thanks() {
        let rig = offered().await;
        assert!(rig.plugin.claims(&turn("Yes.")));
        let yes = rig.plugin.answer(turn("Yes.")).await;
        assert!(
            yes.speech.starts_with("Say each one after me. 「あ」."),
            "{}",
            yes.speech
        );
        // Once it runs, a "yes" is only a take.
        assert!(rig.plugin.shared().expects_short_answer());
        // No thanks: the practice goes on where it was.
        let rig = offered().await;
        assert!(rig.plugin.claims(&turn("No thanks.")));
        let no = rig.plugin.answer(turn("No thanks.")).await;
        assert!(
            no.speech.starts_with("Okay, no voice check."),
            "{}",
            no.speech
        );
        assert!(rig.plugin.shared().has_drill());
        // The offer is over: a "yes" is now just a short reply to the drill, never a start.
        let after = rig.plugin.answer(turn("Yes.")).await;
        assert!(
            !after.speech.contains("Say each one after me"),
            "{}",
            after.speech
        );
        assert!(!rig.plugin.shared().expects_short_answer() || rig.plugin.shared().has_drill());
    }

    #[tokio::test]
    async fn any_other_turn_ends_the_offer_and_the_note_to_the_model() {
        let rig = offered().await;
        rig.fake.say("く");
        rig.plugin.answer(turn("く")).await;
        let after = rig.plugin.answer(turn("Yes.")).await;
        assert!(
            !after.speech.contains("Say each one after me"),
            "a kana turn ended the offer"
        );
        assert!(!rig.plugin.note().unwrap().contains("tuning mode=calibrate"));
        // Left alone, the model is told once.
        let rig = offered().await;
        assert!(rig.plugin.note().unwrap().contains("tuning mode=calibrate"));
        assert!(!rig.plugin.note().unwrap().contains("tuning mode=calibrate"));
    }

    #[tokio::test]
    async fn stopping_the_voice_check_by_voice_gives_the_drill_back_and_negations_do_nothing() {
        let rig = tuning_rig();
        rig.ok(json!({"action": "start", "focus": "kana", "row": "k"}))
            .await;
        rig.plugin.answer(turn("Let's do a voice check")).await;
        assert!(!rig.plugin.shared().has_drill());
        // A second "voice check" does not start it over; it is only a take that was not heard.
        rig.fake.say("");
        let again = rig.plugin.answer(turn("Okay.")).await;
        assert!(
            again.speech.contains("I didn't catch that."),
            "{}",
            again.speech
        );
        // "No voice check" is for the model: nothing here claims it.
        assert!(!rig.plugin.claims(&turn("No voice check, thanks")));
        assert!(rig.plugin.claims(&turn("Stop the voice check")));
        let stop = rig.plugin.answer(turn("Stop the voice check")).await;
        assert!(
            stop.speech
                .starts_with("Okay, no more voice check. We were on"),
            "{}",
            stop.speech
        );
        assert!(rig.plugin.shared().has_drill());
        assert!(
            !rig.plugin.claims(&turn("Stop the voice check")),
            "nothing runs"
        );
        // "Don't reset my voice tuning" is not a reset.
        assert!(!rig.plugin.claims(&turn("Don't reset my voice tuning")));
    }

    #[tokio::test]
    async fn a_taken_back_take_is_asked_again_and_a_reset_survives_the_end_of_a_check() {
        let rig = rig_scoring(Config::default(), crate::score::fake::Fake::saying("あ"));
        let file = rig.dir.path().join("tuning.json");
        rig.ok(json!({"action": "start", "focus": "kana"})).await;
        rig.plugin.answer(turn("voice check")).await;
        rig.fake.say("あ");
        let first = rig.plugin.answer(turn("あ")).await;
        assert_eq!(first.speech, "Got it. 「い」.");
        rig.plugin.turn_taken_back();
        let note = rig.plugin.note().unwrap();
        assert!(note.contains("take 1 of 10"), "{note}");
        // Reset in the middle: the check re-prompts, and when it ends it writes nothing back.
        rig.plugin.answer(turn("あ")).await;
        let reset = rig.plugin.answer(turn("Reset my voice tuning.")).await;
        assert_eq!(
            reset.speech,
            "Done, I've forgotten your voice tuning. 「い」."
        );
        let mut last = None;
        for kana in ["い", "う", "え", "お", "あ", "い", "う", "え", "お"] {
            rig.fake.say(kana);
            last = Some(rig.plugin.answer(turn(kana)).await);
        }
        assert!(last.unwrap().speech.contains("Done."));
        // The takes made before the reset are gone, the later ones count.
        assert!(!file.exists(), "a clear voice leaves no tuning behind");
    }

    #[tokio::test]
    async fn a_check_with_nothing_heard_changes_nothing_and_says_so() {
        let rig = tuning_rig();
        rig.fake.near("か", "あ", 5.5);
        rig.ok(json!({"action": "start", "focus": "kana", "row": "k"}))
            .await;
        rig.plugin.answer(turn("か")).await;
        rig.plugin.answer(turn("I said it right.")).await;
        let eased = rig.ok(json!({"action": "tuning", "mode": "status"})).await;
        rig.ok(json!({"action": "tuning", "mode": "calibrate"}))
            .await;
        rig.fake.say("");
        let mut last = None;
        for _ in 0..20 {
            last = Some(rig.plugin.answer(turn("あ")).await);
        }
        assert!(
            last.unwrap()
                .speech
                .contains("I couldn't hear any of that, so nothing changed."),
        );
        assert_eq!(
            rig.ok(json!({"action": "tuning", "mode": "status"})).await,
            eased
        );
    }

    #[tokio::test]
    async fn the_script_asked_for_finds_a_running_or_saved_no_row_drill() {
        // A running hiragana drill with no row: asking for hiragana keeps it.
        let rig = tuning_rig();
        rig.ok(json!({"action": "start", "focus": "kana"})).await;
        let again = rig
            .ok(json!({"action": "start", "focus": "kana", "script": "hiragana"}))
            .await;
        assert!(again.contains("still running"), "{again}");
        assert!(again.contains("We were on 「あ」."), "{again}");
        // Saved at the end of the conversation: picked up again for the script it was in.
        rig.plugin.session_ended();
        let back = rig
            .ok(json!({"action": "start", "focus": "kana", "script": "hiragana"}))
            .await;
        assert!(back.contains("We were on 「あ」."), "{back}");
        // A katakana drill with no row is its own.
        let kata = rig
            .ok(json!({"action": "start", "focus": "kana", "script": "katakana"}))
            .await;
        assert!(kata.contains("New one: 「ア」."), "{kata}");
        rig.plugin.session_ended();
        let back = rig
            .ok(json!({"action": "start", "focus": "kana", "script": "katakana"}))
            .await;
        assert!(back.contains("We were on 「ア」."), "{back}");
    }

    #[tokio::test]
    async fn tuning_does_not_touch_a_one_mora_word_and_the_cap_is_said_plainly() {
        let rig = tuning_rig();
        // Far enough over the margin to stay flagged however far it is eased.
        rig.fake.near("か", "あ", 20.0);
        let mut said = String::new();
        for _ in 0..4 {
            rig.ok(json!({"action": "start", "focus": "kana", "row": "k"}))
                .await;
            rig.plugin.answer(turn("か")).await;
            said = rig.plugin.answer(turn("I said it right.")).await.speech;
            rig.ok(json!({"action": "stop_drill"})).await;
        }
        assert!(
            said.contains("I can't go any easier on 「か」. Let's practise it."),
            "{said}"
        );
        assert!(!said.contains("voice check"), "{said}");
    }
}
