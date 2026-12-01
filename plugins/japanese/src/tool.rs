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
use crate::reading::{self, Reading};
use crate::romaji;
use crate::session::{Focus, Item, Shared, vocab_line};

/// The rules for the model, returned by `start` (sent once per practice session).
pub const TEACHING_RULES: &str = "\
Teaching rules:
1. You are a patient Japanese tutor for a complete beginner. Speak English; keep each reply to one or two short sentences.
2. Write every Japanese word in Japanese script inside 「」, never romaji, so the Japanese voice says it. Say each Japanese item once per reply.
3. One item at a time: call japanese show for a new word, say it, then \"Repeat after me: 「…」\".
4. Transcripts of short Japanese are unreliable (い may arrive as \"E\", し as \"Sir\"). Never call an attempt right only because the transcript looks close; if you cannot tell, ask for one more try. If it clearly matches, praise briefly and call japanese result correct=true; after a second miss say it split into syllables (「お・は・よう」), call result correct=false and move on.
5. After every 3-4 items, a quick review: a kana is shown and the user reads it aloud; for a word, give the English and the user says the Japanese.
6. Explain grammar only when asked, briefly, with one example. Answer side questions, then return to practice.
7. When the user wants to stop, call japanese stop and give a one-sentence summary.
8. When start says a drill runs by itself, do not run the items yourself: the drill grades each attempt by listening and you only get questions. Answer briefly, then end with the prompt the note gives.";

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
                    "action": {"type": "string", "enum": ["start", "stop", "show", "lookup", "result"]},
                    "focus": {"type": "string", "enum": ["words", "phrases", "kana", "conversation"],
                              "description": "start only; default words"},
                    "text": {"type": "string",
                             "description": "show/result: the Japanese; lookup: a word to search"},
                    "meaning": {"type": "string", "description": "show: the English"},
                    "correct": {"type": "boolean", "description": "result: was the attempt right"}
                },
                "required": ["action"],
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        let shared = &self.0;
        match input.get("action").and_then(Value::as_str) {
            Some("start") => {
                let name = input.get("focus").and_then(Value::as_str);
                let focus = Focus::parse(name).ok_or_else(|| {
                    AgentError::tool("`focus` must be words, phrases, kana or conversation")
                })?;
                // Reading the words may load VOICEVOX: off the async thread.
                let shared = Arc::clone(shared);
                tokio::task::spawn_blocking(move || start(&shared, focus))
                    .await
                    .map_err(|e| AgentError::tool(format!("could not start practice: {e}")))
            }
            Some("stop") => {
                shared.ui.show(None);
                Ok(shared.stop())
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
                Ok(match shared.record(text, correct) {
                    Some(item) => format!("Next: {}", item.line),
                    None => "That's all for today.".to_owned(),
                })
            }
            _ => Err(AgentError::tool(
                "`action` must be start, stop, show, lookup or result",
            )),
        }
    }
}

/// `start`: practice on, the rules, today's items, and the "Today's practice" card.
fn start(shared: &Shared, focus: Focus) -> String {
    let items = shared.start(focus);
    let opening = shared.drill_opening();
    let card = match &opening {
        Some((_, card)) => card.clone(),
        None => practice_card(&items),
    };
    shared.ui.show(Some(card));
    let mut out = format!("{TEACHING_RULES}\n\nPractice on ({}).", focus.name());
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
    shared
        .ui
        .show(Some(show_card(&text, meaning.as_deref(), &reading)));
    Ok(describe(&reading))
}

fn segment(text: impl Into<String>, tone: Tone) -> Segment {
    Segment {
        text: text.into(),
        ruby: None,
        tone,
    }
}

/// The card for a word: the text (with its reading above when it has kanji), the reading with
/// the high moras in the accent colour, the romaji, the meaning, and the voice credit.
fn show_card(text: &str, meaning: Option<&str>, reading: &Reading) -> Card {
    let mut rows = Vec::new();
    rows.push(vec![Segment {
        text: text.to_owned(),
        ruby: (!romaji::is_kana(text) && reading.kana != text).then(|| reading.kana.clone()),
        tone: Tone::Normal,
    }]);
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
        let plugin = JapanesePlugin::from_parts(
            config,
            dir.path().join("progress.json"),
            CardSink::new(move |card| log.lock().unwrap().push(card)),
            analyzer,
            Arc::clone(&fake) as Arc<dyn crate::score::Checker>,
            || NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
        );
        let tool = plugin.tools().remove(0);
        Rig {
            plugin,
            tool,
            cards,
            dir,
            fake,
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
        }
    }

    impl Rig {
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
            json!(["start", "stop", "show", "lookup", "result"])
        );
        assert_eq!(spec.input_schema["required"], json!(["action"]));
        assert_eq!(rig().tool.spoken_hint(&json!({"action": "start"})), None);
        assert_eq!(rig().plugin.tools().len(), 1);
    }

    #[tokio::test]
    async fn start_returns_rules_and_a_few_items_and_turns_the_policy_on() {
        let rig = rig();
        assert_eq!(rig.plugin.listen_policy(), None);
        assert_eq!(rig.plugin.note(), None);
        let out = rig.ok(json!({"action": "start"})).await;
        assert!(out.starts_with("Teaching rules:"));
        assert!(out.contains("Practice on (words)."));
        let (rules, items) = out.split_once("Today:\n").unwrap();
        assert!(rules.contains("「」") && rules.contains("result correct=true"));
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
        let out = rig_with(config).ok(json!({"action": "start"})).await;
        let items = out.split_once("Today:\n").unwrap().1;
        assert_eq!(items.lines().count(), 8);
        assert!(items.chars().count() <= 800);
    }

    #[tokio::test]
    async fn start_with_a_focus_and_a_bad_focus() {
        let rig = rig();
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
        let next = rig.ok(json!({"action": "start", "focus": "kana"})).await;
        let items = next.split_once("Today:\n").unwrap().1;
        assert!(items.starts_with("か (ka)\nき (ki)"), "{items}");
        assert_eq!(items.lines().count(), 5);
    }

    #[tokio::test]
    async fn stop_turns_practice_off_and_summarises() {
        let rig = rig();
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
        rig.ok(json!({"action": "start"})).await;
        assert_eq!(
            rig.plugin.note().as_deref(),
            Some("Japanese practice on (words). Today: 0 done, 0 correct.")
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
        assert_eq!(reply.card.unwrap().rows[0][0].text, "い");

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
    async fn the_recall_pass_records_results_and_the_end_hands_back() {
        let config = Config {
            new_per_day: 1,
            ..Config::default()
        };
        let rig = rig_scoring(config, crate::score::fake::Fake::saying("こんにちわ"));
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
        assert_eq!(
            rig.plugin.note().as_deref(),
            Some("Japanese practice on (words). Today: 1 done, 1 correct.")
        );
    }

    #[tokio::test]
    async fn a_turn_taken_back_leaves_no_trace_but_a_heard_one_stays() {
        let config = Config {
            new_per_day: 1,
            ..Config::default()
        };
        let rig = rig_scoring(config, crate::score::fake::Fake::saying("こんにちわ"));
        rig.ok(json!({"action": "start"})).await;
        // Repeat pass, then the recall attempt that is recorded.
        rig.plugin.answer(turn("Konnichiwa.")).await;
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
}
