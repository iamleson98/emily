//! Tests of the cards the model writes: `drill`, the review, the kanji flow, English answers
//! and the move from the old word pack to the deck.

use std::sync::Arc;

use emily_plugin::{CardSink, Plugin};
use serde_json::{Value, json};

use super::tests::{Rig, hello, reopen, rig_scoring, turn};
use crate::JapanesePlugin;
use crate::config::Config;
use crate::reading::fake::Fake;
use crate::score::fake::Fake as Scorer;

/// A rig whose scorer hears `said`, for a learner who has started every kana.
fn rig_saying(said: &str) -> Rig {
    let rig = rig_scoring(Config::default(), Scorer::saying(said));
    rig.know_kana();
    rig
}

fn drill(cards: Value) -> Value {
    json!({"action": "drill", "cards": cards})
}

#[tokio::test]
async fn the_cards_are_checked_kept_and_the_model_is_told_what_changed() {
    let rig = rig_saying("あめ");
    let out = rig
        .ok(drill(json!([
            {"t": "雨", "r": "あめ", "en": "rain"},
            {"t": "日本", "r": "にほん", "en": "Japan"},
            {"t": "謎", "r": "なぞ", "en": "riddle"},
            {"t": "謎2", "en": "never"},
        ])))
        .await;
    assert!(out.contains("Drill on words."), "{out}");
    assert!(
        out.contains("日本: you wrote にほん, the dictionary reads にっぽん"),
        "{out}"
    );
    assert!(out.contains("no reading for 「謎2」: add `r`"), "{out}");
    assert!(out.contains("could not be confirmed"), "{out}");
    assert!(out.contains("3 new words today."), "{out}");
    assert!(out.contains("Repeat after me: 「雨」."), "{out}");
    let deck = std::fs::read_to_string(rig.dir.path().join("deck.json")).unwrap();
    assert!(
        deck.contains("にっぽん") && deck.contains("\"雨\""),
        "{deck}"
    );
    assert!(!deck.contains("謎2"));
    assert_eq!(
        rig.plugin.shared().taught_meaning("雨").as_deref(),
        Some("rain")
    );
}

#[tokio::test]
async fn an_unconfirmed_reading_is_announced_practised_and_never_recorded() {
    let rig = rig_saying("なぞ");
    let out = rig
        .ok(drill(json!([{"t": "謎", "r": "なぞ", "en": "riddle"}])))
        .await;
    assert!(
        out.contains("I'm going by the reading I was given."),
        "{out}"
    );
    let card = rig.last_card().unwrap();
    assert!(card.footer.unwrap().contains("reading not confirmed"));
    rig.plugin.answer(turn("Nazo.")).await;
    let reply = rig.plugin.answer(turn("Nazo.")).await;
    assert!(reply.speech.contains("1 of 1 right"), "{}", reply.speech);
    assert_eq!(rig.plugin.shared().entry("謎"), None, "never recorded");
}

#[tokio::test]
async fn a_drill_of_cards_is_resumed_the_same_day_without_sending_the_cards_again() {
    let rig = rig_saying("あめ");
    rig.ok(drill(
        json!([{"t": "雨", "en": "rain"}, {"t": "箸", "en": "chopsticks"}]),
    ))
    .await;
    rig.plugin.answer(turn("Ame.")).await;
    rig.plugin.session_ended();
    let next = reopen(&rig, Scorer::saying("あめ"));
    let out = next.ok(json!({"action": "start", "focus": "words"})).await;
    assert!(out.contains("We were on 「"), "{out}");
    // The deck came back too.
    assert_eq!(
        next.plugin.shared().taught_meaning("箸").as_deref(),
        Some("chopsticks")
    );
}

#[tokio::test]
async fn the_cards_need_the_right_focus() {
    let rig = rig_saying("あ");
    for (input, wants) in [
        (json!({"action": "drill"}), "`cards` is required"),
        (json!({"action": "drill", "cards": []}), "list of cards"),
        (
            json!({"action": "drill", "focus": "kana", "cards": ["あ"]}),
            "japanese start",
        ),
        (
            json!({"action": "drill", "focus": "poetry", "cards": ["あ"]}),
            "focus",
        ),
        (
            json!({"action": "drill", "cards": [{"en": "x"}]}),
            "card 1: `t`",
        ),
    ] {
        let why = rig.call(input).await.unwrap_err().to_string();
        assert!(why.contains(wants), "{why}");
    }
}

#[tokio::test]
async fn without_the_scoring_model_the_learner_says_whether_they_got_each_answer() {
    let rig = rig_scoring(Config::default(), Scorer::default());
    rig.know_kana();
    let out = rig.ok(hello()).await;
    assert!(out.contains("Repeat after me: 「こんにちは」."), "{out}");
    let policy = rig.plugin.listen_policy().unwrap();
    assert_eq!(policy.audio_graded, None, "nothing is graded by ear");
    assert!(rig.plugin.claims(&turn("Konnichiwa.")));
    // The repeat cannot be checked: it moves on. The recall shows the answer and asks.
    let reply = rig.plugin.answer(turn("Konnichiwa.")).await;
    assert!(
        reply.speech.contains("How do you say \"Hello\"?"),
        "{}",
        reply.speech
    );
    let reply = rig.plugin.answer(turn("Konnichiwa.")).await;
    assert_eq!(
        reply.speech,
        "I can't check that by ear. It's 「こんにちは」. Did you get it?"
    );
    assert_eq!(rig.plugin.shared().entry("こんにちは"), None);
    let reply = rig.plugin.answer(turn("Yes.")).await;
    assert!(reply.speech.contains("1 of 1 right"), "{}", reply.speech);
    // Nobody checked it: Hard, never Good.
    let entry = rig.plugin.shared().entry("こんにちは").unwrap();
    assert!((entry.s - 1.18385).abs() < 1e-3, "{}", entry.s);
    // A "no" is a miss, recorded as one.
    let other = rig_scoring(Config::default(), Scorer::default());
    other.know_kana();
    other.ok(hello()).await;
    other.plugin.answer(turn("Konnichiwa.")).await;
    other.plugin.answer(turn("Konnichiwa.")).await;
    let reply = other.plugin.answer(turn("No.")).await;
    assert!(reply.speech.contains("0 of 1 right"), "{}", reply.speech);
    assert_eq!(other.plugin.shared().entry("こんにちは").unwrap().wrong, 1);
}

#[tokio::test]
async fn a_word_that_is_also_a_kana_keeps_its_own_key() {
    let rig = rig_saying("は");
    rig.ok(drill(json!([{"t": "は", "en": "topic marker"}])))
        .await;
    rig.plugin.answer(turn("Ha.")).await;
    rig.plugin.answer(turn("Ha.")).await;
    assert!(rig.plugin.shared().entry("s|は").is_some());
    assert_eq!(
        rig.plugin.shared().entry("は").unwrap().correct,
        1,
        "the kana's own key is untouched"
    );
}

#[tokio::test]
async fn a_reading_the_dictionary_gives_another_way_is_accepted_when_it_is_said() {
    let rig = rig_saying("にっぽん");
    rig.ok(drill(json!([{"t": "日本", "r": "にほん", "en": "Japan"}])))
        .await;
    // Said the dictionary's way at the recall: right, and said by the taught reading.
    let reply = rig.plugin.answer(turn("Nippon.")).await;
    assert!(
        reply.speech.contains("How do you say \"Japan\"?"),
        "{}",
        reply.speech
    );
    let reply = rig.plugin.answer(turn("Nippon.")).await;
    assert!(reply.speech.contains("1 of 1 right"), "{}", reply.speech);
    assert!(rig.plugin.shared().entry("日本").is_some());
}

#[tokio::test]
async fn a_word_said_after_a_cue_is_a_harder_recall_in_the_review() {
    let rig = rig_saying("ほん");
    rig.ok(drill(json!([{"t": "ほん", "en": "book"}]))).await;
    rig.plugin.answer(turn("Hon.")).await;
    // The first recall misses, the cue helps, the second is right.
    rig.fake.say("ぼん");
    let reply = rig.plugin.answer(turn("Bon.")).await;
    assert!(
        reply
            .speech
            .starts_with("Not quite. It starts with 「ほ」."),
        "{}",
        reply.speech
    );
    rig.fake.say("ほん");
    rig.plugin.answer(turn("Hon.")).await;
    let hard = rig.plugin.shared().entry("ほん").unwrap();
    assert!((hard.s - 1.18385).abs() < 1e-3, "a first Hard: {}", hard.s);
    // The same word right at once is Good.
    let rig = rig_saying("ほん");
    rig.ok(drill(json!([{"t": "ほん", "en": "book"}]))).await;
    rig.plugin.answer(turn("Hon.")).await;
    rig.plugin.answer(turn("Hon.")).await;
    assert!((rig.plugin.shared().entry("ほん").unwrap().s - 3.173).abs() < 1e-3);
}

#[tokio::test]
async fn english_answers_are_graded_on_the_transcript_and_listened_for_in_english() {
    let rig = rig_saying("あめ");
    let out = rig
        .ok(drill(
            json!([{"t": "雨", "en": "rain|the rain", "k": "mean"}]),
        ))
        .await;
    assert!(out.contains("Repeat after me: 「雨」."), "{out}");
    // The repeat is graded by sound, in both languages.
    let policy = rig.plugin.listen_policy().unwrap();
    assert_eq!(policy.audio_graded, Some(true));
    let reply = rig.plugin.answer(turn("Ame.")).await;
    assert_eq!(reply.speech.split("Good.").count(), 1, "{}", reply.speech);
    assert!(
        reply.speech.contains("What does 「あめ」 mean?"),
        "{}",
        reply.speech
    );
    assert_eq!(reply.card.as_ref().unwrap().title, "What does it mean?");
    // The answer is read from the transcript, in English, with the accepted words ready.
    let policy = rig.plugin.listen_policy().unwrap();
    assert_eq!(policy.audio_graded, None);
    assert_eq!(policy.languages, Some(vec!["en".to_owned()]));
    assert!(policy.vocabulary.iter().any(|w| w == "the rain"));
    assert!(rig.plugin.claims(&turn("It means rain.")));
    assert!(
        !rig.plugin
            .claims(&turn("Why is that one different from the other?"))
    );
    // A wrong answer is named and helped with its first letter; a right one finishes the set.
    let reply = rig.plugin.answer(turn("Snow.")).await;
    assert_eq!(
        reply.speech,
        "I heard \"Snow\". Not quite. It starts with the letter R. Try again."
    );
    let reply = rig.plugin.answer(turn("It's rain, I think.")).await;
    assert!(reply.speech.contains("1 of 1 right"), "{}", reply.speech);
    // Alone on its card, the meaning is what the review keeps.
    assert!(rig.plugin.shared().entry("m|雨").is_some());
}

#[tokio::test]
async fn a_meaning_asked_beside_another_kind_is_practice_and_the_other_kind_is_recorded() {
    let rig = rig_saying("あめ");
    rig.ok(drill(json!([{"t": "雨", "en": "rain", "k": "say,mean"}])))
        .await;
    // After the repeat the meaning comes first, then saying it: both asked, only the sound is
    // recorded.
    let reply = rig.plugin.answer(turn("Ame.")).await;
    assert!(
        reply.speech.contains("What does 「あめ」 mean?"),
        "{}",
        reply.speech
    );
    let reply = rig.plugin.answer(turn("Rain.")).await;
    assert!(
        reply.speech.contains("How do you say \"rain\"?"),
        "{}",
        reply.speech
    );
    let reply = rig.plugin.answer(turn("Ame.")).await;
    assert!(reply.speech.contains("2 of 2 right"), "{}", reply.speech);
    assert!(rig.plugin.shared().entry("雨").is_some());
    assert!(rig.plugin.shared().entry("m|雨").is_none());
}

#[tokio::test]
async fn a_kanji_is_taught_by_a_note_then_its_words_are_echoed_asked_and_read() {
    let rig = rig_saying("たべる");
    let out = rig
        .ok(json!({"action": "drill", "focus": "kanji", "cards": [
            {"t": "食", "en": "eat", "hint": "A roof over a pot.", "ex": ["食べる|to eat", "食う|to eat (rough)|eat", "飲む|to drink"]}]}))
        .await;
    assert!(
        out.contains("This kanji means \"eat\". You will meet it in 「たべる」 and 「くう」."),
        "{out}"
    );
    assert!(
        out.contains("「飲む」 does not contain 食, left out"),
        "a word without the kanji is left out: {out}"
    );
    assert!(
        out.contains("One way to remember it: A roof over a pot."),
        "{out}"
    );
    assert_eq!(rig.last_card().unwrap().hero[0].text, "食");
    // The note is only listened to.
    let reply = rig.plugin.answer(turn("Okay.")).await;
    assert!(
        reply.speech.contains("Repeat after me: 「食べる」."),
        "{}",
        reply.speech
    );
    assert_eq!(rig.plugin.shared().entry("r|食べる"), None);
    rig.fake.say("たべる");
    rig.plugin.answer(turn("Taberu.")).await;
    rig.fake.say("くう");
    let reply = rig.plugin.answer(turn("Kuu.")).await;
    // What each word means comes first, in English, then reading it aloud.
    assert!(
        reply.speech.contains("What does 「たべる」 mean?"),
        "{}",
        reply.speech
    );
    rig.plugin.answer(turn("To eat.")).await;
    let reply = rig.plugin.answer(turn("Eat.")).await;
    assert!(
        reply.speech.contains("read each one aloud"),
        "{}",
        reply.speech
    );
    assert_eq!(reply.card.unwrap().title, "Read this");
    rig.fake.say("たべる");
    rig.plugin.answer(turn("Taberu.")).await;
    rig.fake.say("くう");
    let reply = rig.plugin.answer(turn("Kuu.")).await;
    assert!(reply.speech.contains("4 of 4 right"), "{}", reply.speech);
    assert!(rig.plugin.shared().entry("r|食べる").is_some());
    assert!(rig.plugin.shared().entry("r|食う").is_some());
    assert!(
        rig.plugin.shared().entry("m|食う").is_none(),
        "meaning is practice beside reading"
    );
    // The model learns what was taught, in the profile line.
    let line = rig.plugin.shared().profile_line();
    assert!(
        line.contains("taught 1 kanji 食") && line.contains("last taught kanji:食"),
        "{line}"
    );
}

#[tokio::test]
async fn the_review_mixes_kana_words_and_kanji_words_with_no_model() {
    let rig = rig_saying("あ");
    rig.ok(drill(json!([{"t": "雨", "en": "rain", "k": "say,read"}])))
        .await;
    rig.ok(json!({"action": "stop"})).await;
    for key in ["ア", "雨", "r|雨"] {
        rig.plugin.shared().answer_for_tests(key, true);
    }
    rig.day.store(3, std::sync::atomic::Ordering::SeqCst);
    assert!(rig.plugin.check_in().is_none(), "three are not five");
    let out = rig.ok(json!({"action": "start", "focus": "review"})).await;
    assert!(out.contains("3 to review today."), "{out}");
    assert!(out.contains("3 due now"), "{out}");
    // Each is only recalled, the word twice (read, then said), in an order that changes daily.
    let mut card = rig.last_card().unwrap();
    let mut titles = Vec::new();
    for _ in 0..3 {
        titles.push(card.title.clone());
        rig.fake.say(if card.hero.is_empty() {
            "あめ"
        } else {
            "あ"
        });
        let reply = rig.plugin.answer(turn("Ah.")).await;
        if let Some(next) = reply.card {
            card = next;
        }
        if titles.len() == 3 {
            assert!(reply.speech.contains("3 of 3 right"), "{}", reply.speech);
        }
    }
    titles.sort();
    assert_eq!(titles, ["Read this", "Read this", "Say it in Japanese"]);
    // All three were recorded once more.
    assert_eq!(rig.plugin.shared().entry("r|雨").unwrap().correct, 2);
}

#[test]
fn words_practised_before_the_deck_are_copied_into_it_once() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("progress.json"),
        r#"{"items":{
            "水":{"box":2,"due":"2026-12-05","first":"2026-12-01","correct":2,"wrong":0},
            "あ":{"box":3,"due":"2026-12-05","first":"2026-12-01","correct":3,"wrong":0}}}"#,
    )
    .unwrap();
    let build = || {
        JapanesePlugin::from_parts(
            Config::default(),
            dir.path().join("progress.json"),
            CardSink::none(),
            Arc::new(Fake),
            Arc::new(Scorer::default()),
            || chrono::NaiveDate::from_ymd_opt(2026, 12, 6).unwrap(),
        )
    };
    let plugin = build();
    assert_eq!(
        plugin.shared().taught_meaning("水").as_deref(),
        Some("Water")
    );
    assert_eq!(
        plugin.shared().taught_meaning("あ"),
        None,
        "kana stay out of the deck"
    );
    // The old entry is still there, due, and the review can ask for it.
    let due = plugin.shared().entry("水").unwrap();
    assert_eq!(
        (due.level, due.s),
        (2, 0.0),
        "the old entry is read from its box"
    );
    assert!(plugin.check_in().is_none());
    let deck = std::fs::read_to_string(dir.path().join("deck.json")).unwrap();
    assert!(deck.contains("みず"), "{deck}");
    // A second start does not copy again, and keeps what the model changed since.
    std::fs::write(
        dir.path().join("deck.json"),
        deck.replace("\"Water\"", "\"water, the drink\""),
    )
    .unwrap();
    let again = build();
    assert_eq!(
        again.shared().taught_meaning("水").as_deref(),
        Some("water, the drink")
    );
}

#[tokio::test]
async fn after_a_drill_of_cards_more_goes_to_the_model_which_is_told_to_send_more() {
    let rig = rig_saying("ほん");
    rig.ok(drill(json!([{"t": "ほん", "en": "book"}]))).await;
    rig.plugin.answer(turn("Hon.")).await;
    let reply = rig.plugin.answer(turn("Hon.")).await;
    assert!(reply.speech.contains("1 of 1 right"), "{}", reply.speech);
    assert!(
        !rig.plugin.claims(&turn("More.")),
        "the model plans the next cards"
    );
    let note = rig.plugin.note().unwrap();
    assert!(
        note.contains("The drill ended") && note.contains("start or drill"),
        "{note}"
    );
    // It is said once.
    assert!(!rig.plugin.note().unwrap().contains("The drill ended"));
}

#[tokio::test]
async fn a_cloze_is_answered_with_its_word_and_comes_back_in_the_review() {
    let rig = rig_saying("りんご");
    let out = rig
        .ok(drill(json!([{
            "t": "私は＿を食べます", "r": "わたしはりんごをたべます",
            "fill": "りんご", "en": "I eat an apple"
        }])))
        .await;
    assert!(
        out.contains("1 new word today. Fill in the blank. It means \"I eat an apple\"."),
        "{out}"
    );
    // The whole sentence is not the answer; only the word, which the scorer hears in the same run.
    rig.fake.say("わたしはりんごをたべます");
    let reply = rig.plugin.answer(turn("Okay.")).await;
    assert!(
        reply.speech.starts_with("Just the missing word."),
        "{}",
        reply.speech
    );
    assert_eq!(reply.card.unwrap().title, "Fill the blank");
    rig.fake.say("りんご");
    let reply = rig.plugin.answer(turn("Okay.")).await;
    assert!(reply.speech.contains("1 of 1 right"), "{}", reply.speech);
    assert!(rig.plugin.shared().entry("c|私は＿を食べます").is_some());
    // The next day it is due, and the review asks it again from the deck alone.
    rig.day.store(2, std::sync::atomic::Ordering::SeqCst);
    let out = rig.ok(json!({"action": "start", "focus": "review"})).await;
    assert!(
        out.contains("1 to review today. Fill in the blank. It means \"I eat an apple\"."),
        "{out}"
    );
    assert!(!out.contains("going by the reading I was given"), "{out}");
}

#[tokio::test]
async fn a_conjugation_card_makes_the_forms_the_dictionary_confirms() {
    let rig = rig_saying("たべる");
    let out = rig
        .ok(drill(json!([
            {"t": "食べる", "en": "eat", "g": "ichidan", "forms": "masu,ta"},
            {"t": "行く", "en": "go", "g": "godan", "forms": "te"},
        ])))
        .await;
    assert!(
        out.contains("「行って」 left out: the dictionary does not read it いって"),
        "{out}"
    );
    let deck = std::fs::read_to_string(rig.dir.path().join("deck.json")).unwrap();
    for kept in ["食べます", "食べた", "\"行く\""] {
        assert!(deck.contains(kept), "{kept}: {deck}");
    }
    assert!(
        !deck.contains("食べて") && !deck.contains("行って"),
        "{deck}"
    );
    assert!(out.contains("4 new words today."), "{out}");
}

#[tokio::test]
async fn a_word_it_is_mixed_up_with_is_heard_beside_it_after_the_lesson() {
    let rig = rig_saying("おばあさん");
    rig.ok(drill(
        json!([{"t": "おばあさん", "en": "grandmother", "vs": "おばさん"}]),
    ))
    .await;
    rig.plugin.answer(turn("Obaasan.")).await;
    let reply = rig.plugin.answer(turn("Obaasan.")).await;
    assert!(
        reply
            .speech
            .contains("This is 「おばさん」, this is 「おばあさん」. Say 「おばあさん」."),
        "{}",
        reply.speech
    );
    assert_eq!(reply.card.unwrap().title, "Compare");
    let reply = rig.plugin.answer(turn("Obaasan.")).await;
    assert!(reply.speech.contains("1 of 1 right"), "{}", reply.speech);
}

#[tokio::test]
async fn a_word_said_for_another_word_of_the_deck_is_logged_as_a_mix_up() {
    let rig = rig_saying("おじさん");
    rig.ok(drill(json!([
        {"t": "おばさん", "en": "aunt"},
        {"t": "おじさん", "en": "uncle"},
    ])))
    .await;
    // Asked for おばさん twice, the learner says おじさん each time: logged once for the drill.
    rig.plugin.answer(turn("Ojisan.")).await;
    assert_eq!(
        rig.plugin.shared().confusion_count("おばさん", "おじさん"),
        1
    );
    rig.plugin.answer(turn("Ojisan.")).await;
    assert_eq!(
        rig.plugin.shared().confusion_count("おばさん", "おじさん"),
        1
    );
    // Saying the right word logs nothing.
    rig.plugin.answer(turn("Ojisan.")).await;
    assert_eq!(
        rig.plugin.shared().confusion_count("おじさん", "おばさん"),
        0
    );
}
