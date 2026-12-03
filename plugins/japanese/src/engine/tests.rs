//! Tests of the drill state machine.

use super::cards::SUMMARY_ROWS;
use super::lines::{PRAISE, meet_speech};
use super::*;
use crate::config::Strictness;
use crate::grading::speech::pitch_hint;
use crate::grading::speech::word_hint;
use crate::score::{Check, Fault, Limits, Verdict};
use crate::srs::schedule::Grade;
use emily_plugin::Tone;

use crate::score::ctc::tests::speaking;

fn normal() -> Limits {
    Strictness::Normal.limits()
}

fn kana_items() -> Vec<DrillItem> {
    ["あ", "い"]
        .iter()
        .map(|k| DrillItem {
            key: (*k).into(),
            text: (*k).into(),
            kana: (*k).into(),
            romaji: if *k == "あ" { "a".into() } else { "i".into() },
            meaning: None,
            hint: crate::kana::hints::shape(k),
            table_kana: true,
            fresh: true,
            tones: None,
            ..Default::default()
        })
        .collect()
}

fn said(spoken: &str, target: &str) -> Check {
    ctc::check(&speaking(spoken), &ctc::to_hiragana(target))
}

#[test]
fn an_unsure_reply_that_scores_fine_is_graded_like_an_attempt() {
    let mut drill = Drill::new(kana_items(), None).unwrap();
    let step = drill.unsure(Some(&said("あ", "あ")), &normal());
    assert!(
        step.speech.contains("Next new one: 「い」."),
        "{}",
        step.speech
    );
}

#[test]
fn an_unsure_reply_that_sounds_wrong_is_not_counted() {
    let mut drill = Drill::new(kana_items(), None).unwrap();
    let before = drill.current().key.clone();
    let step = drill.unsure(Some(&said("い", "あ")), &normal());
    assert!(step.speech.starts_with("I heard 「"), "{}", step.speech);
    assert!(step.speech.ends_with("Say 「あ」."), "{}", step.speech);
    assert_eq!(step.record, None);
    assert_eq!(drill.current().key, before);
    assert_eq!(drill.tries, 0);
    // Nothing usable from the scorer: just ask again.
    let step = drill.unsure(None, &normal());
    assert_eq!(step.speech, "Say 「あ」.");
}

/// The audio of a lone small kana: nothing a learner would mean to say.
fn stray(target: &str) -> Check {
    said("ゃ", target)
}

#[test]
fn audio_that_is_not_an_attempt_is_not_graded_and_the_second_pauses_the_drill() {
    let mut drill = Drill::new(kana_items(), None).unwrap();
    let step = drill.attempt(Some(&stray("あ")), &normal());
    assert_eq!(step.speech, "That didn't sound like 「あ」. Say 「あ」.");
    assert_eq!(
        (step.record, step.finished, step.paused),
        (None, false, false)
    );
    assert_eq!(drill.tries, 0);
    assert_eq!(drill.current().key, "あ");
    // A real attempt in between starts the count again.
    drill.attempt(Some(&said("い", "あ")), &normal());
    let step = drill.attempt(Some(&stray("あ")), &normal());
    assert!(!step.finished, "{}", step.speech);
    // Two in a row on the item: paused, nothing counted.
    let step = drill.attempt(Some(&stray("あ")), &normal());
    assert!(step.finished && step.paused, "{}", step.speech);
    assert_eq!(step.record, None);
    assert_eq!(step.card.title, "Paused");
    assert!(step.speech.contains("pause"), "{}", step.speech);
    assert_eq!(drill.right, 0);
}

#[test]
fn a_new_item_starts_the_unrelated_count_again() {
    let mut drill = Drill::new(kana_items(), None).unwrap();
    drill.attempt(Some(&stray("あ")), &normal());
    drill.command(Command::Skip);
    let step = drill.attempt(Some(&stray("い")), &normal());
    assert!(!step.finished, "{}", step.speech);
}

#[test]
fn two_wrong_sounds_heard_as_english_in_a_row_become_a_normal_miss() {
    let mut drill = Drill::new(kana_items(), None).unwrap();
    let step = drill.unsure(Some(&said("い", "あ")), &normal());
    assert!(step.speech.starts_with("I heard 「"), "{}", step.speech);
    assert_eq!(drill.tries, 0);
    // The second: the hint of a normal first miss.
    let step = drill.unsure(Some(&said("い", "あ")), &normal());
    assert!(step.speech.starts_with("Close:"), "{}", step.speech);
    assert_eq!(drill.tries, 1);
    // The third: moved on.
    let step = drill.unsure(Some(&said("い", "あ")), &normal());
    assert!(step.speech.contains("Let's move on"), "{}", step.speech);
    assert_eq!(drill.current().key, "い");
    // A real attempt in between resets the run.
    let mut drill = Drill::new(kana_items(), None).unwrap();
    drill.unsure(Some(&said("い", "あ")), &normal());
    drill.attempt(Some(&said("い", "あ")), &normal());
    let step = drill.unsure(Some(&said("い", "あ")), &normal());
    assert!(step.speech.starts_with("I heard"), "{}", step.speech);
}

#[test]
fn an_unsure_reply_that_is_no_attempt_is_asked_again_then_pauses() {
    let mut drill = Drill::new(kana_items(), None).unwrap();
    let step = drill.unsure(Some(&stray("あ")), &normal());
    assert!(
        step.speech.starts_with("That didn't sound like"),
        "{}",
        step.speech
    );
    let step = drill.unsure(Some(&stray("あ")), &normal());
    assert!(step.paused);
}

#[test]
fn a_saved_drill_is_picked_up_where_it_was() {
    let mut drill = Drill::new(kana_items(), Some("VOICEVOX:No.7".into())).unwrap();
    drill.attempt(Some(&said("あ", "あ")), &normal());
    drill.attempt(Some(&said("い", "あ")), &normal());
    let json = serde_json::to_string(&drill).unwrap();
    let mut back: Drill = serde_json::from_str(&json).unwrap();
    assert_eq!(back.current().key, "い");
    assert_eq!(back.tries, 1);
    back.rewind();
    assert_eq!(back.tries, 0);
    let (line, card) = back.resume_opening();
    assert!(
        line.starts_with("We were on 「い」. New one: 「い」."),
        "{line}"
    );
    assert_eq!(card.title, "New kana");
}

#[test]
fn a_new_kana_set_is_met_then_recalled_in_reverse_and_records_only_recall() {
    let mut drill = Drill::new(kana_items(), Some("VOICEVOX:No.7".into())).unwrap();
    let (opening, card) = drill.opening();
    let hint = crate::kana::hints::shape("あ").unwrap();
    assert!(
        opening.starts_with("2 new kana today. New one: 「あ」. A "),
        "{opening}"
    );
    assert!(opening.ends_with("Say 「あ」."), "{opening}");
    assert_eq!(card.title, "New kana");
    assert_eq!(card.footer.as_deref(), Some("1 of 4 · VOICEVOX:No.7"));
    assert!(card.rows.iter().flatten().any(|s| s.text == hint));

    let step = drill.attempt(Some(&said("あ", "あ")), &normal());
    assert!(
        step.speech.contains("Next new one: 「い」."),
        "{}",
        step.speech
    );
    assert_eq!(step.record, None);

    let step = drill.attempt(Some(&said("い", "い")), &normal());
    assert!(
        step.speech.contains("Now without my help"),
        "{}",
        step.speech
    );
    assert!(step.speech.ends_with("Read the one on the screen."));
    assert_eq!(step.card.title, "Read this");
    assert!(step.card.rows.is_empty(), "recall shows only the kana");
    assert_eq!(step.card.hero.len(), 1);
    assert_eq!(step.card.hero[0].text, "い", "recall runs in reverse");
    assert_eq!(step.card.hero[0].caption, None, "no romaji while reading");
    assert_eq!(drill.stage(), Stage::Recall);

    let step = drill.attempt(Some(&said("い", "い")), &normal());
    assert_eq!(step.record, Some(("い".into(), Grade::Good)));
    assert!(
        step.speech.contains("「い」."),
        "the answer is said: {}",
        step.speech
    );

    let step = drill.attempt(Some(&said("え", "あ")), &normal());
    // The first miss shows the answer, so it is recorded as a miss there and then.
    assert_eq!(step.speech, "Not quite. It's 「あ」. Say it.");
    assert_eq!(step.record, Some(("あ".into(), Grade::Again)));
    assert!(!step.finished);
    // What follows is practice: a hint, then moving on, nothing more recorded.
    let step = drill.attempt(Some(&said("え", "あ")), &normal());
    assert!(step.speech.starts_with("Close:"), "{}", step.speech);
    assert_eq!(step.record, None);
    let step = drill.attempt(Some(&said("え", "あ")), &normal());
    assert_eq!(step.record, None);
    assert!(!step.finished, "the missed one is asked once more first");
    assert!(step.speech.contains("Let's move on"), "{}", step.speech);
    assert!(
        step.speech
            .contains("Once more for the ones you missed. Read the one on the screen."),
        "{}",
        step.speech
    );
    assert_eq!(drill.stage(), Stage::Retry);
    // The retry is practice: a right answer records nothing and the miss stands.
    let step = drill.attempt(Some(&said("あ", "あ")), &normal());
    assert_eq!(step.record, None);
    assert!(step.finished);
    assert!(step.speech.contains("1 of 2 right"), "{}", step.speech);
    assert!(step.speech.contains("review 「あ」"), "{}", step.speech);
    assert_eq!(step.card.rows[0][0].tone, Tone::Bad);
}

/// Kana items: the first `reviews` are already learned, the next `new` are fresh.
fn mixed(reviews: usize, new: usize) -> Vec<DrillItem> {
    let chars = [
        ("あ", "a"),
        ("い", "i"),
        ("う", "u"),
        ("え", "e"),
        ("お", "o"),
        ("か", "ka"),
        ("き", "ki"),
        ("く", "ku"),
        ("け", "ke"),
    ];
    chars[..reviews + new]
        .iter()
        .enumerate()
        .map(|(n, (k, r))| DrillItem {
            key: (*k).into(),
            text: (*k).into(),
            kana: (*k).into(),
            romaji: (*r).into(),
            meaning: None,
            hint: crate::kana::hints::shape(k),
            table_kana: true,
            tones: None,
            fresh: n >= reviews,
            ..Default::default()
        })
        .collect()
}

/// The queue as (item, stage letter) pairs, e.g. `["あR", "いM"]`.
fn queue(drill: &Drill) -> Vec<String> {
    drill
        .steps
        .iter()
        .map(|&(i, stage)| {
            let letter = match stage {
                Stage::Meet => "M",
                Stage::Repeat => "P",
                Stage::Recall => "R",
                Stage::Note => "U",
                Stage::Contrast => "C",
                Stage::Retry => "T",
            };
            format!("{}{letter}", drill.items[i].text)
        })
        .collect()
}

#[test]
fn reviews_come_first_then_new_kana_in_groups_of_three_recalled_in_reverse() {
    // Two reviews (あい) and seven new kana (うえおかきくけ): groups of 3, 3 and 1.
    let drill = Drill::new(mixed(2, 7), None).unwrap();
    assert_eq!(
        queue(&drill),
        [
            "あR", "いR", "うM", "えM", "おM", "おR", "えR", "うR", "かM", "きM", "くM", "くR",
            "きR", "かR", "けM", "けR"
        ]
    );
    // Meet steps never come before a review, and every kana is recalled once.
    assert_eq!(
        drill.steps.iter().filter(|s| s.1 == Stage::Recall).count(),
        9
    );
}

#[test]
fn reviews_then_meets_are_announced_naturally() {
    let mut drill = Drill::new(mixed(2, 4), None).unwrap();
    let (opening, card) = drill.opening();
    assert_eq!(
        opening,
        "2 to review and 4 new kana today. Read the one on the screen."
    );
    assert_eq!(card.title, "Read this");
    drill.attempt(Some(&said("あ", "あ")), &normal());
    let step = drill.attempt(Some(&said("い", "い")), &normal());
    assert!(
        step.speech.contains("Now some new ones. New one: 「う」."),
        "{}",
        step.speech
    );
    assert_eq!(step.card.title, "New kana");
    for (spoken, next) in [("う", "え"), ("え", "お")] {
        let step = drill.attempt(Some(&said(spoken, spoken)), &normal());
        assert!(
            step.speech.contains(&format!("Next new one: 「{next}」.")),
            "{}",
            step.speech
        );
    }
    // The third meet, then the group's recall (お, え, う), then group two begins.
    for spoken in ["お", "お", "え", "う"] {
        drill.attempt(Some(&said(spoken, spoken)), &normal());
    }
    assert_eq!(drill.stage(), Stage::Meet);
    assert_eq!(drill.current().text, "か");
}

#[test]
fn a_drill_of_only_reviews_never_meets_or_repeats() {
    let mut drill = Drill::new(mixed(3, 0), None).unwrap();
    assert_eq!(queue(&drill), ["あR", "いR", "うR"]);
    let (opening, card) = drill.opening();
    assert_eq!(opening, "3 to review today. Read the one on the screen.");
    assert_eq!(card.title, "Read this");
    for spoken in ["あ", "い"] {
        let step = drill.attempt(Some(&said(spoken, spoken)), &normal());
        assert_eq!(step.card.title, "Read this");
        assert!(step.record.is_some());
    }
    let step = drill.attempt(Some(&said("う", "う")), &normal());
    assert!(step.finished);
    assert!(step.speech.contains("3 of 3 right"), "{}", step.speech);
}

#[test]
fn the_meet_card_and_speech_show_the_hint_in_a_normal_tone() {
    let drill = Drill::new(kana_items(), None).unwrap();
    let hint = crate::kana::hints::shape("あ").unwrap();
    let card = drill.card(None);
    assert_eq!(card.title, "New kana");
    assert_eq!(card.hero[0].text, "あ");
    assert_eq!(card.hero[0].caption.as_deref(), Some("a"));
    assert!(!card.hero_arrow);
    assert_eq!(card.rows[0][0].text, hint);
    assert_eq!(card.rows[0][0].tone, Tone::Normal);
    let mut shown = hint.clone();
    shown.replace_range(..1, &hint[..1].to_uppercase());
    assert_eq!(
        drill.prompt(),
        format!("New one: 「あ」. {shown}. Say 「あ」.")
    );
    // With no hint the speech is just the two parts.
    let mut item = kana_items().remove(0);
    item.hint = None;
    assert_eq!(
        meet_speech("New one", &item, false),
        "New one: 「あ」. Say 「あ」."
    );
    // A hint that already ends with a full stop does not get two.
    item.hint = Some("looks like the letters t and a.".into());
    assert_eq!(
        meet_speech("Next new one", &item, false),
        "Next new one: 「あ」. Looks like the letters t and a. Say 「あ」."
    );
}

#[test]
fn meet_commands_behave_like_repeat() {
    let mut drill = Drill::new(kana_items(), None).unwrap();
    assert_eq!(drill.command(Command::Again).speech, drill.prompt());
    assert_eq!(
        drill.command(Command::Slower).speech,
        "Slowly: 「あ」. Now you."
    );
    let step = drill.command(Command::DontKnow);
    assert_eq!(step.speech, "Just copy me: 「あ」.");
    assert_eq!(step.record, None);
    let step = drill.command(Command::Skip);
    assert!(
        step.speech.contains("Next new one: 「い」."),
        "{}",
        step.speech
    );
    assert_eq!(drill.stage(), Stage::Meet);
}

#[test]
fn a_miss_in_meet_gets_the_hint_then_moves_on_without_a_record() {
    let mut drill = Drill::new(kana_items(), None).unwrap();
    let step = drill.attempt(Some(&said("え", "あ")), &normal());
    assert!(step.speech.starts_with("Close:"), "{}", step.speech);
    assert_eq!(step.record, None);
    let step = drill.attempt(Some(&said("え", "あ")), &normal());
    assert!(step.speech.starts_with("Let's move on"), "{}", step.speech);
    assert_eq!(step.record, None);
    assert_eq!(drill.current().text, "い");
}

#[test]
fn only_recall_results_are_recorded_and_counted() {
    let mut drill = Drill::new(mixed(1, 2), None).unwrap();
    let mut records = Vec::new();
    let mut last = None;
    // Queue: あR, いM, うM, うR, いR
    for spoken in ["あ", "い", "う", "う", "い"] {
        let step = drill.attempt(Some(&said(spoken, spoken)), &normal());
        records.push(step.record.clone());
        last = Some(step);
    }
    assert_eq!(
        records,
        [
            Some(("あ".into(), Grade::Good)),
            None,
            None,
            Some(("う".into(), Grade::Good)),
            Some(("い".into(), Grade::Good)),
        ]
    );
    let last = last.unwrap();
    assert!(last.finished);
    assert!(last.speech.contains("3 of 3 right"), "{}", last.speech);
    assert_eq!(last.card.title, "3 of 3 right");
}

#[test]
fn a_meet_miss_is_not_in_the_summary_missed_list() {
    let mut drill = Drill::new(mixed(0, 1), None).unwrap();
    drill.attempt(Some(&said("え", "あ")), &normal());
    drill.attempt(Some(&said("え", "あ")), &normal());
    let step = drill.attempt(Some(&said("あ", "あ")), &normal());
    assert!(step.finished);
    assert!(step.speech.contains("1 of 1 right"), "{}", step.speech);
    assert!(!step.speech.contains("review"), "{}", step.speech);
}

#[test]
fn a_miss_in_repeat_names_the_sound_and_shows_the_mora_map() {
    let items = vec![DrillItem {
        key: "おばあさん".into(),
        text: "おばあさん".into(),
        kana: "おばあさん".into(),
        romaji: "obaasan".into(),
        meaning: Some("grandmother".into()),
        hint: None,
        fresh: true,
        tones: None,
        kind: Kind::Say,
        ..Default::default()
    }];
    let mut drill = Drill::new(items, None).unwrap();
    let step = drill.attempt(Some(&said("おばさん", "おばあさん")), &normal());
    assert_eq!(
        step.speech,
        "Close: hold 「あ」 longer, it's a long sound. Again: 「おばあさん」."
    );
    let map = step.card.rows.last().unwrap();
    let tones: Vec<Tone> = map.iter().map(|s| s.tone).collect();
    assert_eq!(
        tones,
        [Tone::Good, Tone::Good, Tone::Bad, Tone::Good, Tone::Good]
    );
    let step = drill.attempt(Some(&said("おばさん", "おばあさん")), &normal());
    assert!(step.speech.starts_with("Let's move on"), "{}", step.speech);
    assert!(
        step.speech.contains("How do you say \"grandmother\"?"),
        "{}",
        step.speech
    );
    assert_eq!(step.card.title, "Say it in Japanese");
    assert_eq!(step.card.rows[0][0].text, "grandmother");
}

#[test]
fn nothing_heard_asks_again_without_counting() {
    let mut drill = Drill::new(kana_items(), None).unwrap();
    let step = drill.attempt(Some(&said("", "あ")), &normal());
    assert_eq!(step.speech, "I didn't catch that. Say 「あ」.");
    assert_eq!(drill.tries, 0);
    // Silence counts toward the pause like any other non-attempt.
    let step = drill.attempt(None, &normal());
    assert!(step.finished && step.paused, "{}", step.speech);
    assert_eq!(step.record, None);
    assert_eq!(drill.current().key, "あ");
}

#[test]
fn an_answer_is_hidden_only_in_an_unrevealed_recall() {
    let mut drill = Drill::new(mixed(1, 0), None).unwrap();
    assert!(drill.recalling());
    drill.command(Command::DontKnow);
    assert!(!drill.recalling());
    let meet = Drill::new(kana_items(), None).unwrap();
    assert!(!meet.recalling());
}

#[test]
fn commands_repeat_slow_down_skip_and_reveal() {
    let items = vec![DrillItem {
        key: "こんにちは".into(),
        text: "こんにちは".into(),
        kana: "こんにちわ".into(),
        romaji: "konnichiwa".into(),
        meaning: Some("Hello".into()),
        hint: None,
        fresh: true,
        tones: None,
        kind: Kind::Say,
        ..Default::default()
    }];
    let mut drill = Drill::new(items, None).unwrap();
    assert_eq!(drill.command(Command::Again).speech, "Say 「こんにちは」.");
    assert_eq!(
        drill.command(Command::Slower).speech,
        "Slowly: 「こ、ん、に、ち、わ」. Now you."
    );
    let step = drill.command(Command::Skip);
    assert!(
        step.speech.contains("How do you say \"Hello\"?"),
        "{}",
        step.speech
    );
    let step = drill.command(Command::DontKnow);
    assert_eq!(step.speech, "It's 「こんにちは」. Say it.");
    assert_eq!(step.record, Some(("こんにちは".into(), Grade::Again)));
    assert_eq!(step.card.title, "Repeat after me");
    // After the answer was shown, a right attempt is practice: nothing more is recorded.
    let step = drill.attempt(Some(&said("こんにちわ", "こんにちわ")), &normal());
    assert_eq!(step.record, None);
    assert!(!step.finished, "the word comes back once more");
    let step = drill.attempt(Some(&said("こんにちわ", "こんにちわ")), &normal());
    assert_eq!(step.record, None);
    assert!(step.finished);
    assert!(step.speech.contains("0 of 1 right"), "{}", step.speech);
}

#[test]
fn the_note_is_one_short_line_with_the_step_the_prompt_and_the_hint() {
    let drill = Drill::new(kana_items(), None).unwrap();
    let note = drill.note();
    assert!(
        note.starts_with("A drill runs by itself: step 1 of 4, 「あ」, meet a new kana."),
        "{note}"
    );
    assert!(note.contains("Prompt: New one: 「あ」."), "{note}");
    assert!(note.ends_with("never score attempts yourself."), "{note}");
    assert!(
        !note.contains("stop_drill"),
        "the rules say that, not the note"
    );
    assert!(note.len() < 450, "{note}");
    let hint = crate::kana::hints::shape("あ").unwrap();
    assert!(
        note.contains(&format!("Shape hint for 「あ」: \"{hint}\"")),
        "{note}"
    );
    // Recall and word stages are named too.
    let review = Drill::new(mixed(1, 0), None).unwrap();
    assert!(
        review.note().contains("step 1 of 1, 「あ」, recall."),
        "{}",
        review.note()
    );
    let words = Drill::new(hashi(), None).unwrap();
    assert!(!words.note().contains("Shape hint"));
}

#[test]
fn dont_know_in_recall_shows_romaji_and_the_shape_hint() {
    let mut drill = Drill::new(mixed(2, 0), None).unwrap();
    let step = drill.command(Command::DontKnow);
    let texts: Vec<&str> = step
        .card
        .rows
        .iter()
        .flatten()
        .map(|s| s.text.as_str())
        .collect();
    let hint = crate::kana::hints::shape("あ").unwrap();
    assert_eq!(step.card.hero[0].caption.as_deref(), Some("a"));
    assert!(texts.contains(&hint.as_str()), "{texts:?}");
}

fn hashi() -> Vec<DrillItem> {
    vec![DrillItem {
        key: "はし".into(),
        text: "はし".into(),
        kana: "はし".into(),
        romaji: "hashi".into(),
        meaning: Some("chopsticks".into()),
        hint: None,
        fresh: true,
        tones: Some(vec![true, false]),
        kind: Kind::Say,
        ..Default::default()
    }]
}

/// An attempt at はし with the sounds right and the pitch step as given.
fn with_pitch(step: f32) -> Check {
    let mut check = said("はし", "はし");
    check.pitch = Some(crate::score::pitch::Pitch {
        tones: vec![true, false],
        steps: vec![Some(step)],
    });
    check
}

#[test]
fn a_pitch_only_miss_in_repeat_says_the_sounds_were_right_and_marks_the_step() {
    let mut drill = Drill::new(hashi(), None).unwrap();
    // The pitch rose where it should drop.
    let step = drill.attempt(Some(&with_pitch(2.5)), &normal());
    assert_eq!(
        step.speech,
        "Sounds right. Pitch: 「はし」 goes high, then low. Again: 「はし」."
    );
    let tones: Vec<Tone> = step
        .card
        .rows
        .last()
        .unwrap()
        .iter()
        .map(|s| s.tone)
        .collect();
    assert_eq!(tones, [Tone::Warn, Tone::Warn]);
    assert_eq!(step.record, None);
    // A second miss moves on without a record, as sounds do.
    let step = drill.attempt(Some(&with_pitch(2.5)), &normal());
    assert!(step.speech.starts_with("Let's move on"), "{}", step.speech);
    assert_eq!(drill.stage(), Stage::Recall);
    // A step in the right direction, or too small to be sure, is fine.
    let mut drill = Drill::new(hashi(), None).unwrap();
    let step = drill.attempt(Some(&with_pitch(-3.0)), &normal());
    assert!(
        step.speech.contains("Now without my help"),
        "{}",
        step.speech
    );
    let mut drill = Drill::new(hashi(), None).unwrap();
    let step = drill.attempt(Some(&with_pitch(0.4)), &normal());
    assert!(
        step.speech.contains("Now without my help"),
        "{}",
        step.speech
    );
}

#[test]
fn pitch_is_described_by_its_shape() {
    let item = |text: &str, tones: &[bool]| DrillItem {
        key: text.into(),
        text: text.into(),
        kana: text.into(),
        romaji: String::new(),
        meaning: None,
        hint: None,
        fresh: false,
        tones: Some(tones.to_vec()),
        ..Default::default()
    };
    assert_eq!(
        pitch_hint(&item("はし", &[true, false]), "はし"),
        "「はし」 goes high, then low."
    );
    assert_eq!(
        pitch_hint(&item("はし", &[false, true]), "はし"),
        "「はし」 starts low and rises."
    );
    assert_eq!(
        pitch_hint(&item("にほん", &[false, true, false]), "にほん"),
        "「にほん」 rises, then drops after 「ほ」."
    );
}

#[test]
fn sounds_come_before_length_and_length_before_pitch() {
    let items = vec![DrillItem {
        key: "ゆっくり".into(),
        text: "ゆっくり".into(),
        kana: "ゆっくり".into(),
        romaji: "yukkuri".into(),
        meaning: None,
        hint: None,
        fresh: true,
        tones: Some(vec![false, true, true, true]),
        kind: Kind::Say,
        ..Default::default()
    }];
    let wrong_pitch = crate::score::pitch::Pitch {
        tones: vec![false, true, true, true],
        steps: vec![Some(-3.0), None, None],
    };
    // Pitch alone.
    let mut check = said("ゆっくり", "ゆっくり");
    check.pitch = Some(wrong_pitch.clone());
    let mut drill = Drill::new(items.clone(), None).unwrap();
    assert!(
        drill
            .attempt(Some(&check), &normal())
            .speech
            .starts_with("Sounds right. Pitch:")
    );
    // A too-short っ as well: the length is named first.
    check.lengths[1] = Some(crate::score::length::Measured {
        ratio: 0.1,
        fault: Fault::MissingPause,
    });
    let mut drill = Drill::new(items.clone(), None).unwrap();
    let speech = drill.attempt(Some(&check), &normal()).speech;
    assert!(
        speech.starts_with("Close: add the little pause"),
        "{speech}"
    );
    // A wrong sound as well: the sound is named first.
    let mut wrong = said("ゆくり", "ゆっくり");
    wrong.pitch = Some(wrong_pitch);
    wrong.lengths[1] = check.lengths[1].clone();
    let mut drill = Drill::new(items, None).unwrap();
    let speech = drill.attempt(Some(&wrong), &normal()).speech;
    assert!(
        speech.starts_with("Close: add the little pause"),
        "{speech}"
    );
    assert_eq!(
        wrong.verdict(&normal()),
        Verdict::Sound(1, &Fault::MissingPause)
    );
}

#[test]
fn in_recall_a_pitch_only_miss_counts_as_right_and_is_kept_for_the_summary() {
    let mut drill = Drill::new(hashi(), None).unwrap();
    drill.attempt(Some(&with_pitch(-3.0)), &normal());
    assert_eq!(drill.stage(), Stage::Recall);
    let step = drill.attempt(Some(&with_pitch(2.5)), &normal());
    assert_eq!(step.record, Some(("はし".into(), Grade::Good)));
    assert_eq!(step.pitch_miss.as_deref(), Some("はし"));
    assert!(step.finished);
    assert!(step.speech.contains("1 of 1 right"), "{}", step.speech);
    assert!(
        step.speech.contains("Pitch to practise: 「はし」."),
        "{}",
        step.speech
    );
    assert_eq!(step.card.rows[0][0].tone, Tone::Warn);
    // Without a pitch miss the summary says nothing about pitch.
    let mut drill = Drill::new(hashi(), None).unwrap();
    drill.attempt(Some(&with_pitch(-3.0)), &normal());
    let step = drill.attempt(Some(&with_pitch(-3.0)), &normal());
    assert!(!step.speech.contains("Pitch"), "{}", step.speech);
    assert_eq!(step.pitch_miss, None);
}

/// Kana items straight from the kana table: `fresh` ones are met, the others reviewed.
fn pack_items(kana: &str, fresh: bool) -> Vec<DrillItem> {
    kana.chars()
        .map(|c| {
            let k = c.to_string();
            DrillItem {
                key: k.clone(),
                text: k.clone(),
                kana: k.clone(),
                romaji: romaji::to_romaji(&k),
                meaning: None,
                hint: crate::kana::hints::shape(&k),
                tones: None,
                fresh,
                table_kana: true,
                ..Default::default()
            }
        })
        .collect()
}

fn partner(kana: &str) -> DrillItem {
    pack_items(kana, false).remove(0)
}

const K_RULE: &str =
    "Two small marks at the top right make a softer, buzzing sound. 「か」 becomes 「が」.";

#[test]
fn a_marked_group_starts_with_its_rule_and_each_family_has_its_own() {
    let drill = Drill::new(pack_items("がぎぐげござじず", true), None).unwrap();
    assert_eq!(
        queue(&drill),
        [
            "がU", "がM", "ぎM", "ぐM", "ぐR", "ぎR", "がR", "げM", "ごM", "ごR", "げR", "ざU",
            "ざM", "じM", "ずM", "ずR", "じR", "ざR"
        ]
    );
    let drill = Drill::new(pack_items("ぱぴ", true), None).unwrap();
    assert_eq!(
        drill.prompt(),
        "A small circle at the top right turns 「は」 into 「ぱ」. Say okay to go on."
    );
    // Kana that are only reviewed, and plain kana, have no rule.
    let review = Drill::new(pack_items("がぎ", false), None).unwrap();
    assert!(queue(&review).iter().all(|s| s.ends_with('R')));
    let plain = Drill::new(pack_items("かき", true), None).unwrap();
    assert_eq!(queue(&plain), ["かM", "きM", "きR", "かR"]);
}

#[test]
fn the_rule_is_said_once_and_any_reply_moves_on_without_grading() {
    let mut drill = Drill::new(pack_items("がぎ", true), None).unwrap();
    let (opening, card) = drill.opening();
    assert_eq!(
        opening,
        format!("2 new kana today. {K_RULE} Say okay to go on.")
    );
    assert_eq!(card.title, "New rule");
    assert_eq!(card.rows[0][0].text, "かきくけこ \u{2192} がぎぐげご");
    // Saying nothing sensible, or the wrong sound, is not a miss: it moves on.
    let step = drill.attempt(Some(&said("い", "が")), &normal());
    assert_eq!(
        step.speech,
        "Okay. 「か」 with the marks is 「が」. Say 「が」."
    );
    assert_eq!(
        (step.record, drill.tries, drill.stage()),
        (None, 0, Stage::Meet)
    );
    // "Again", "slower" and "I don't know" hear it once more; "skip" moves on.
    let mut drill = Drill::new(pack_items("がぎ", true), None).unwrap();
    for command in [Command::Again, Command::Slower, Command::DontKnow] {
        let step = drill.command(command);
        assert!(step.speech.starts_with(K_RULE), "{}", step.speech);
        assert_eq!(drill.stage(), Stage::Note);
    }
    drill.command(Command::Skip);
    assert_eq!(drill.stage(), Stage::Meet);
    // The same through "unsure" (a short reply the recogniser wrote as English).
    let mut drill = Drill::new(pack_items("がぎ", true), None).unwrap();
    let step = drill.unsure(None, &normal());
    assert!(step.speech.starts_with("Okay. 「か」"), "{}", step.speech);
    assert!(drill.note().contains("hear a rule") || drill.stage() == Stage::Meet);
}

#[test]
fn marked_pairs_are_met_one_at_a_time_with_a_note_for_the_rare_ones() {
    let mut drill = Drill::new(pack_items("じ", true), None).unwrap();
    drill.command(Command::Skip);
    assert_eq!(
        drill.prompt(),
        "「し」 with the marks is 「じ」. It is said like the J in jam. Say 「じ」."
    );
    // Before じ and ず have been met, the rare ones do not name them.
    let mut drill = Drill::new(pack_items("ぢづ", true), None).unwrap();
    drill.command(Command::Skip);
    assert_eq!(
        drill.prompt(),
        "「ち」 with the marks is 「ぢ」. It is rare. Say 「ぢ」."
    );
    let mut drill = Drill::new(pack_items("ぢづ", true), None)
        .unwrap()
        .knowing(KnownKana::of(&["じ", "ず"]));
    drill.command(Command::Skip);
    assert_eq!(
        drill.prompt(),
        "「ち」 with the marks is 「ぢ」. It sounds just like 「じ」, and it is rare. Say 「ぢ」."
    );
    let step = drill.attempt(Some(&said("ぢ", "ぢ")), &normal());
    assert!(step.speech.ends_with("Say 「づ」."), "{}", step.speech);
    assert!(
        step.speech
            .contains("「つ」 with the marks is 「づ」. It sounds just like 「ず」")
    );
    let handa = Drill::new(pack_items("ぱ", true), None).unwrap();
    assert_eq!(
        Drill { at: 1, ..handa }.prompt(),
        "「は」 with the circle is 「ぱ」. Say 「ぱ」."
    );
}

#[test]
fn a_meeting_shows_the_plain_and_the_marked_kana_big_side_by_side() {
    let mut drill = Drill::new(pack_items("が", true), None).unwrap();
    let rule = drill.card(None);
    assert_eq!(
        rule.hero
            .iter()
            .map(|g| g.text.as_str())
            .collect::<Vec<_>>(),
        ["か", "が"]
    );
    assert!(rule.hero_arrow);
    drill.command(Command::Skip);
    let meet = drill.card(None);
    assert_eq!(meet.title, "New kana");
    assert_eq!(meet.hero[0].caption.as_deref(), Some("ka"));
    assert_eq!(meet.hero[1].caption.as_deref(), Some("ga"));
    // The hint line sits below them.
    assert_eq!(
        meet.rows[0][0].text,
        crate::kana::hints::shape("が").unwrap()
    );
    assert_eq!(meet.rows[0][0].tone, Tone::Normal);
}

#[test]
fn a_recall_card_is_only_the_glyph_and_the_romaji_comes_back_after_a_miss() {
    let mut drill = Drill::new(pack_items("あい", false), None).unwrap();
    let card = drill.card(None);
    assert_eq!((card.hero.len(), card.hero[0].caption.clone()), (1, None));
    assert!(card.rows.is_empty());
    let step = drill.attempt(Some(&said("え", "あ")), &normal());
    assert_eq!(step.speech, "Not quite. It's 「あ」. Say it.");
    assert_eq!(step.card.hero[0].caption.as_deref(), Some("a"));
    // A right second try is practice: the miss stands.
    let step = drill.attempt(Some(&said("あ", "あ")), &normal());
    assert_eq!(step.record, None);
    assert_eq!(drill.right, 0);
    let mut drill = Drill::new(pack_items("あい", false), None).unwrap();
    let step = drill.command(Command::DontKnow);
    assert_eq!(step.card.hero[0].caption.as_deref(), Some("a"));
}

#[test]
fn a_wrong_sound_is_reported_as_a_confusion() {
    let mut drill = Drill::new(pack_items("だ", false), None).unwrap();
    let step = drill.attempt(Some(&said("た", "だ")), &normal());
    assert_eq!(step.confusion, Some(("だ".to_owned(), "た".to_owned())));
    let step = drill.attempt(Some(&said("だ", "だ")), &normal());
    assert_eq!(step.confusion, None);
}

#[test]
fn a_contrast_follows_the_group_and_is_graded_but_not_recorded() {
    let wanted = vec![("だ".to_owned(), partner("た"))];
    let drill = Drill::new(pack_items("たちつてとなにぬねの", true), None)
        .unwrap()
        .planned(Some("t".into()), wanted.clone());
    // No group has だ: nothing is added.
    assert!(!queue(&drill).iter().any(|s| s.ends_with('C')));
    let mut drill = Drill::new(pack_items("あいだ", false), None)
        .unwrap()
        .planned(None, wanted);
    assert_eq!(queue(&drill), ["あR", "いR", "だR", "だC"]);
    drill.attempt(Some(&said("あ", "あ")), &normal());
    drill.attempt(Some(&said("い", "い")), &normal());
    let step = drill.attempt(Some(&said("だ", "だ")), &normal());
    assert!(
        step.speech
            .ends_with("A quick comparison. This is 「た」, this is 「だ」. Say 「だ」."),
        "{}",
        step.speech
    );
    assert_eq!(step.record, Some(("だ".into(), Grade::Good)));
    let card = step.card;
    assert_eq!(card.title, "Compare");
    assert_eq!(
        card.hero
            .iter()
            .map(|g| (g.text.as_str(), g.caption.as_deref()))
            .collect::<Vec<_>>(),
        [("た", Some("ta")), ("だ", Some("da"))]
    );
    assert!(!card.hero_arrow);
    // Said the other one: graded against だ, a hint, a confusion, still nothing recorded.
    let step = drill.attempt(Some(&said("た", "だ")), &normal());
    assert!(step.speech.starts_with("Close:"), "{}", step.speech);
    assert_eq!(step.confusion, Some(("だ".to_owned(), "た".to_owned())));
    let step = drill.attempt(Some(&said("だ", "だ")), &normal());
    assert_eq!(step.record, None);
    assert!(
        step.finished && step.speech.contains("3 of 3 right"),
        "{}",
        step.speech
    );
}

#[test]
fn a_drill_has_at_most_two_contrasts_one_per_group() {
    let wanted = vec![
        ("あ".to_owned(), partner("お")),
        ("い".to_owned(), partner("り")),
        ("う".to_owned(), partner("く")),
        ("え".to_owned(), partner("せ")),
    ];
    // Four groups of one kana (a review, then three fresh groups of at most three).
    let drill = Drill::new(mixed(1, 8), None).unwrap().planned(None, wanted);
    let contrasts = queue(&drill).iter().filter(|s| s.ends_with('C')).count();
    assert_eq!(contrasts, MAX_CONTRASTS);
    assert_eq!(drill.contrasts.len(), 2);
    // One kana is never contrasted twice.
    let twice = vec![
        ("あ".to_owned(), partner("お")),
        ("あ".to_owned(), partner("い")),
    ];
    let drill = Drill::new(mixed(1, 0), None).unwrap().planned(None, twice);
    assert_eq!(queue(&drill), ["あR", "あC"]);
}

#[test]
fn dots_footer_and_the_end_of_the_set_say_where_it_stands() {
    let mut drill = Drill::new(
        pack_items("がぎぐげご", false),
        Some("VOICEVOX:No.7".into()),
    )
    .unwrap()
    .planned(Some("dakuten-k".into()), Vec::new())
    .then(Some("S to Z".into()));
    let card = drill.card(None);
    assert_eq!(card.dots, vec![Tone::Dim; 5]);
    assert_eq!(
        card.footer.as_deref(),
        Some("K row \u{2192} G · 1 of 5 · VOICEVOX:No.7")
    );
    drill.attempt(Some(&said("が", "が")), &normal());
    drill.command(Command::DontKnow);
    let step = drill.attempt(Some(&said("ぎ", "ぎ")), &normal());
    assert_eq!(step.record, None, "revealed, so practice");
    drill.attempt(Some(&said("ぐ", "ぐ")), &normal());
    drill.attempt(Some(&said("げ", "げ")), &normal());
    let card = drill.card(None);
    assert_eq!(
        card.dots,
        [Tone::Good, Tone::Bad, Tone::Good, Tone::Good, Tone::Dim]
    );
    drill.attempt(Some(&said("ご", "ご")), &normal());
    // The one that was shown comes back at the end.
    let step = drill.attempt(Some(&said("ぎ", "ぎ")), &normal());
    assert!(step.finished);
    assert!(
        step.speech.contains("That's the K-to-G set: 4 of 5 right."),
        "{}",
        step.speech
    );
    assert!(
        step.speech.ends_with(
            "Next: S to Z. Say \"next\" to go on, or \"again\" to practise this set once more."
        ),
        "{}",
        step.speech
    );
    // A plain row says "row", and the last row has no next one.
    let mut drill = Drill::new(pack_items("か", false), None)
        .unwrap()
        .planned(Some("k".into()), Vec::new())
        .then(Some("the S row".into()));
    let step = drill.attempt(Some(&said("か", "か")), &normal());
    assert!(
        step.speech.contains("That's the K row set: 1 of 1 right."),
        "{}",
        step.speech
    );
    assert!(
        step.speech.contains("Next: the S row. Say \"next\""),
        "{}",
        step.speech
    );
}

#[test]
fn a_word_card_tones_down_kana_the_learner_has_not_started() {
    let item = hashi().remove(0);
    let known = KnownKana::of(&["は"]);
    let drill = Drill::new(vec![item.clone()], None).unwrap().knowing(known);
    let card = drill.card(None);
    let tones: Vec<(&str, Tone)> = card.rows[0]
        .iter()
        .map(|s| (s.text.as_str(), s.tone))
        .collect();
    assert_eq!(tones, [("は", Tone::Normal), ("し", Tone::Warn)]);
    // Nothing known (an old saved drill): no colouring at all.
    let drill = Drill::new(vec![item], None).unwrap();
    assert_eq!(drill.card(None).rows[0].len(), 1);
}

#[test]
fn a_wrong_sound_is_logged_once_per_kana_in_a_drill() {
    let mut drill = Drill::new(pack_items("だ", false), None).unwrap();
    let first = drill.attempt(Some(&said("た", "だ")), &normal());
    assert!(first.confusion.is_some());
    // The same slip again, now in practice, is not logged a second time.
    let second = drill.attempt(Some(&said("た", "だ")), &normal());
    assert_eq!(second.confusion, None);
}

#[test]
fn a_passed_contrast_settles_the_pair() {
    let mut drill = Drill::new(pack_items("だ", false), None)
        .unwrap()
        .planned(None, vec![("だ".to_owned(), partner("た"))]);
    drill.attempt(Some(&said("だ", "だ")), &normal());
    assert_eq!(drill.stage(), Stage::Contrast);
    let wrong = drill.attempt(Some(&said("た", "だ")), &normal());
    assert_eq!(wrong.settled, None);
    let step = drill.attempt(Some(&said("だ", "だ")), &normal());
    assert_eq!(step.settled, Some(("だ".to_owned(), "た".to_owned())));
}

#[test]
fn noise_at_a_rule_says_it_again_once_and_words_move_on() {
    let mut drill = Drill::new(pack_items("が", true), None).unwrap();
    let step = drill.hear_rule(false);
    assert!(step.speech.starts_with(K_RULE), "{}", step.speech);
    assert_eq!(drill.stage(), Stage::Note);
    let step = drill.hear_rule(false);
    assert!(step.speech.starts_with("Okay."), "{}", step.speech);
    assert_eq!(drill.stage(), Stage::Meet);
    let mut drill = Drill::new(pack_items("が", true), None).unwrap();
    drill.hear_rule(true);
    assert_eq!(drill.stage(), Stage::Meet);
}

#[test]
fn a_kana_card_never_gets_a_mora_map_and_every_hint_fits_two_lines() {
    let mut drill = Drill::new(pack_items("あい", true), None).unwrap();
    let step = drill.attempt(Some(&said("え", "あ")), &normal());
    assert!(step.speech.starts_with("Close:"), "{}", step.speech);
    // Only the hint row, never the map under it.
    assert_eq!(step.card.rows.len(), 1);
    assert_eq!(
        step.card.rows[0][0].text,
        crate::kana::hints::shape("あ").unwrap()
    );
    for kana in crate::kana::table().hiragana() {
        if let Some(hint) = crate::kana::hints::shape(&kana.char) {
            assert!(hint.chars().count() <= 70, "{}: {hint}", kana.char);
        }
    }
}

#[test]
fn the_summary_card_fits_whatever_the_set_size() {
    let mut drill = Drill::new(pack_items("あいうえおかきく", false), None).unwrap();
    let mut last = drill.command(Command::Skip);
    while !last.finished {
        last = drill.attempt(Some(&said("あ", "あ")), &normal());
        if drill.at < drill.steps.len() {
            let item = drill.current().kana.clone();
            last = drill.attempt(Some(&said(&item, &item)), &normal());
        }
    }
    assert_eq!(last.card.rows.len(), 1, "one row of kana");
    assert_eq!(last.card.dots.len(), 8);
    // Words: a few rows and a count of the rest.
    let drill = Drill::new(
        words(&["ほん", "みず", "いぬ", "ねこ", "とり", "はな"]),
        None,
    )
    .unwrap();
    let card = drill.summary_card();
    assert_eq!(card.rows.len(), SUMMARY_ROWS + 1);
    assert_eq!(card.rows[SUMMARY_ROWS][0].text, "and 3 more");
}

#[test]
fn a_kana_brought_back_for_a_contrast_counts_but_is_not_recorded() {
    let mut drill = Drill::new(pack_items("だ", false), None)
        .unwrap()
        .practising(vec!["だ".to_owned()]);
    let step = drill.attempt(Some(&said("だ", "だ")), &normal());
    assert_eq!(step.record, None);
    assert_eq!(drill.right, 1);
    // A miss is not a recorded miss either.
    let mut drill = Drill::new(pack_items("だ", false), None)
        .unwrap()
        .practising(vec!["だ".to_owned()]);
    let step = drill.attempt(Some(&said("た", "だ")), &normal());
    assert_eq!(step.record, None);
    assert!(step.speech.starts_with("Close:"), "{}", step.speech);
}

#[test]
fn a_skipped_new_kana_makes_the_end_line_offer_the_rest_of_the_row() {
    let make = |kana: &str| {
        Drill::new(pack_items(kana, true), None)
            .unwrap()
            .planned(Some("k".into()), Vec::new())
            .then(Some("the S row".into()))
    };
    // One of four skipped, the rest right (3 in 4): the rest of the row is offered.
    let mut drill = make("かきくけ");
    for kana in ["か", "き", "く", "く", "き"] {
        drill.attempt(Some(&said(kana, kana)), &normal());
    }
    drill.command(Command::Skip);
    drill.attempt(Some(&said("け", "け")), &normal());
    let step = drill.attempt(Some(&said("け", "け")), &normal());
    assert!(
        step.finished && step.speech.contains("Next: the rest of this row. Say"),
        "{}",
        step.speech
    );
    // Everything skipped is not a pass: the set is practised once more, no next offered.
    let mut drill = make("かき");
    let mut step = drill.command(Command::Skip);
    while !step.finished {
        step = drill.command(Command::Skip);
    }
    assert!(!drill.passed());
    assert!(!step.speech.contains("Next:"), "{}", step.speech);
    assert!(
        step.speech.ends_with("Say \"again\" to practise it."),
        "{}",
        step.speech
    );
    // Nothing skipped: the named row stands.
    let mut drill = make("かき");
    let mut step = drill.attempt(Some(&said("か", "か")), &normal());
    for kana in ["き", "き", "か"] {
        step = drill.attempt(Some(&said(kana, kana)), &normal());
    }
    assert!(
        step.finished && step.speech.contains("Next: the S row. Say"),
        "{}",
        step.speech
    );
}

/// Word items (text and kana the same) for the tests of the word drill.
fn words(list: &[&str]) -> Vec<DrillItem> {
    list.iter()
        .map(|w| DrillItem {
            key: (*w).into(),
            text: (*w).into(),
            kana: (*w).into(),
            romaji: romaji::to_romaji(w),
            meaning: Some(format!("meaning of {w}")),
            hint: None,
            fresh: true,
            tones: None,
            kind: Kind::Say,
            ..Default::default()
        })
        .collect()
}

#[test]
fn words_are_taken_three_at_a_time_repeated_then_recalled() {
    let list = ["ほん", "みず", "いぬ", "ねこ", "とり", "はな", "つき"];
    let mut drill = Drill::new(words(&list), None).unwrap();
    let queue: Vec<&str> = drill
        .steps
        .iter()
        .map(|&(i, stage)| match stage {
            Stage::Repeat => ["ほん", "みず", "いぬ", "ねこ", "とり", "はな", "つき"][i],
            _ => ["r1", "r2", "r3", "r4", "r5", "r6", "r7"][i],
        })
        .collect();
    assert_eq!(
        queue,
        [
            "ほん", "みず", "いぬ", "r1", "r2", "r3", "ねこ", "とり", "はな", "r4", "r5", "r6",
            "つき", "r7"
        ]
    );
    // Repeat the first three, recall them, then a new group starts.
    let mut step = drill.attempt(Some(&said("ほん", "ほん")), &normal());
    assert!(step.speech.contains("Next: 「みず」."), "{}", step.speech);
    for word in ["みず", "いぬ"] {
        step = drill.attempt(Some(&said(word, word)), &normal());
    }
    assert!(
        step.speech.contains("Now without my help"),
        "{}",
        step.speech
    );
    for word in ["ほん", "みず", "いぬ"] {
        step = drill.attempt(Some(&said(word, word)), &normal());
    }
    assert!(
        step.speech.contains("Next few. Repeat after me: 「ねこ」."),
        "{}",
        step.speech
    );
    assert_eq!(drill.right, 3);
}

/// A word drill with one word, past the repeat, at the recall.
fn recalling_one_word() -> Drill {
    let mut drill = Drill::new(words(&["ほん"]), None).unwrap();
    drill.attempt(Some(&said("ほん", "ほん")), &normal());
    assert_eq!(drill.stage(), Stage::Recall);
    drill
}

#[test]
fn a_word_recall_is_helped_with_its_first_sound_then_shown_then_practised() {
    let mut drill = recalling_one_word();
    // First miss: the first sound, nothing recorded, the answer still hidden.
    let step = drill.attempt(Some(&said("ぼん", "ほん")), &normal());
    assert_eq!(step.speech, "Not quite. It starts with 「ほ」. Try again.");
    assert_eq!(step.record, None);
    assert!(drill.recalling());
    // Second miss: the answer is shown and the miss is recorded.
    let step = drill.attempt(Some(&said("ぼん", "ほん")), &normal());
    assert_eq!(step.speech, "Not quite. It's 「ほん」. Say it.");
    assert_eq!(step.record, Some(("ほん".into(), Grade::Again)));
    assert!(!drill.recalling());
    // One practice repeat: right, and nothing more is recorded; the word comes back once.
    let step = drill.attempt(Some(&said("ほん", "ほん")), &normal());
    assert_eq!(step.record, None);
    assert!(!step.finished);
    assert!(
        step.speech
            .contains("Once more for the ones you missed. How do you say"),
        "{}",
        step.speech
    );
    let step = drill.attempt(Some(&said("ほん", "ほん")), &normal());
    assert_eq!(step.record, None);
    assert!(step.finished);
    assert!(step.speech.contains("0 of 1 right"), "{}", step.speech);
}

#[test]
fn a_missed_recall_is_asked_once_more_at_the_end_and_not_recorded_again() {
    let mut drill = Drill::new(pack_items("あい", false), None).unwrap();
    let step = drill.attempt(Some(&said("え", "あ")), &normal());
    assert_eq!(step.record, Some(("あ".into(), Grade::Again)));
    assert_eq!(queue(&drill), ["あR", "いR", "あT"]);
    // The practice repeat after the reveal, then the next one.
    drill.attempt(Some(&said("あ", "あ")), &normal());
    let step = drill.attempt(Some(&said("い", "い")), &normal());
    assert_eq!(step.record, Some(("い".into(), Grade::Good)));
    assert_eq!(drill.stage(), Stage::Retry);
    assert!(step.speech.contains("Once more for the ones you missed."));
    // Missing the retry does not schedule another one, or record anything.
    drill.attempt(Some(&said("え", "あ")), &normal());
    assert_eq!(drill.steps.len(), 3);
    let step = drill.attempt(Some(&said("え", "あ")), &normal());
    assert_eq!(step.record, None);
    assert!(step.finished, "{}", step.speech);
    assert!(step.speech.contains("1 of 2 right"), "{}", step.speech);
    // "I don't know" at a recall also brings the item back; a retry's does not.
    let mut drill = Drill::new(pack_items("あ", false), None).unwrap();
    drill.command(Command::DontKnow);
    assert_eq!(queue(&drill), ["あR", "あT"]);
    drill.attempt(Some(&said("あ", "あ")), &normal());
    let step = drill.command(Command::DontKnow);
    assert_eq!(step.record, None, "already recorded once");
    assert_eq!(drill.steps.len(), 2);
}

#[test]
fn the_second_miss_of_an_item_says_how_to_make_the_sound() {
    let mut drill = Drill::new(pack_items("が", false), None).unwrap();
    // First miss: the answer is shown, no tip yet.
    let step = drill.attempt(Some(&said("あ", "が")), &normal());
    assert_eq!(step.speech, "Not quite. It's 「が」. Say it.");
    // Second miss: what was heard, how to fix it, then the item again.
    let step = drill.attempt(Some(&said("あ", "が")), &normal());
    assert_eq!(
        step.speech,
        "Close: that sounded like 「あ」, not 「が」. Tip: Start with a soft G at the back \
         of your throat, like the g in \"go\". Again: 「が」."
    );
    // The third miss moves on; no tip is repeated.
    let step = drill.attempt(Some(&said("あ", "が")), &normal());
    assert!(!step.speech.contains("Tip:"), "{}", step.speech);
    // A tip also rides on a word's reveal (the second miss) and on a move-on.
    let mut drill = Drill::new(words(&["がく"]), None).unwrap();
    drill.attempt(Some(&said("がく", "がく")), &normal());
    let step = drill.attempt(Some(&said("あく", "がく")), &normal());
    assert!(step.speech.starts_with("Not quite. It starts with 「が」."));
    assert!(!step.speech.contains("Tip:"), "{}", step.speech);
    let step = drill.attempt(Some(&said("あく", "がく")), &normal());
    assert!(
        step.speech
            .starts_with("Not quite. It's 「がく」. Say it. Tip:"),
        "{}",
        step.speech
    );
}

/// A miss of `target` heard as `spoken`, on a pair that tuning found mixed: the learner's own
/// careful takes sit as close to the rival as the rival itself.
fn mixed_miss(spoken: &str, target: &str) -> Check {
    let mut check = said(spoken, target);
    check.picked = Some(ctc::Picked {
        pair: format!("{target}>{spoken}"),
        raw: 20.0,
        extra: 10.0,
        mixed: true,
    });
    check
}

#[test]
fn a_mixed_pair_says_its_tip_on_the_first_miss_and_only_once() {
    let mut drill = Drill::new(pack_items("と", false), None).unwrap();
    let step = drill.attempt(Some(&mixed_miss("ど", "と")), &normal());
    assert!(
        step.speech
            .starts_with("Not quite. It's 「と」. Say it. Tip: It's a soft sound"),
        "{}",
        step.speech
    );
    // Said once only, on the practice that follows too.
    let step = drill.attempt(Some(&mixed_miss("ど", "と")), &normal());
    assert!(!step.speech.contains("Tip:"), "{}", step.speech);
    // The same miss on a pair that is not mixed waits for the second one.
    let mut drill = Drill::new(pack_items("と", false), None).unwrap();
    let step = drill.attempt(Some(&said("ど", "と")), &normal());
    assert!(!step.speech.contains("Tip:"), "{}", step.speech);
    let step = drill.attempt(Some(&said("ど", "と")), &normal());
    assert!(step.speech.contains("Tip:"), "{}", step.speech);
}

#[test]
fn an_item_missed_three_times_gets_one_try_a_step_and_keeps_its_retry() {
    // か: the recall is missed (the answer is shown, a retry is queued), then two practice misses.
    let mut drill = Drill::new(pack_items("かき", false), None).unwrap();
    let step = drill.attempt(Some(&said("え", "か")), &normal());
    assert_eq!(step.record, Some(("か".into(), Grade::Again)));
    assert_eq!(queue(&drill), ["かR", "きR", "かT"]);
    let step = drill.attempt(Some(&said("え", "か")), &normal());
    assert!(step.speech.starts_with("Close:"), "{}", step.speech);
    let step = drill.attempt(Some(&said("え", "か")), &normal());
    assert!(step.speech.contains("Let's move on"), "{}", step.speech);
    assert_eq!(queue(&drill), ["かR", "きR", "かT"], "the retry stays");
    drill.attempt(Some(&said("き", "き")), &normal());
    assert_eq!(
        (drill.current().key.as_str(), drill.stage()),
        ("か", Stage::Retry)
    );
    // The retry comes after a break, and it is one try: a miss moves on at once.
    let step = drill.attempt(Some(&said("え", "か")), &normal());
    assert!(step.finished && step.record.is_none(), "{}", step.speech);
    assert!(step.speech.contains("Let's move on"), "{}", step.speech);
    assert!(
        step.speech.contains("review 「か」 again soon"),
        "{}",
        step.speech
    );
    // Missed twice as a new kana, then in recall: still recorded and asked again at the end, and
    // the practice after the answer is shown moves on at once.
    let mut drill = Drill::new(pack_items("あ", true), None).unwrap();
    drill.attempt(Some(&said("え", "あ")), &normal());
    let step = drill.attempt(Some(&said("え", "あ")), &normal());
    assert!(step.speech.contains("Let's move on"), "{}", step.speech);
    assert_eq!(drill.stage(), Stage::Recall);
    let step = drill.attempt(Some(&said("え", "あ")), &normal());
    assert_eq!(step.record, Some(("あ".into(), Grade::Again)));
    assert_eq!(queue(&drill), ["あM", "あR", "あT"]);
    let step = drill.attempt(Some(&said("え", "あ")), &normal());
    assert!(step.speech.contains("Let's move on"), "{}", step.speech);
    assert_eq!(drill.stage(), Stage::Retry);
    let step = drill.attempt(Some(&said("え", "あ")), &normal());
    assert!(step.finished && step.record.is_none(), "{}", step.speech);
}

/// A check that said `spoken` right but where a wrong sound nearly won by `gain`.
fn near(spoken: &str, target: &str, gain: f64) -> Check {
    let mut check = said(spoken, target);
    check.moras[0] = (gain, Some(Fault::Sound("い".into())));
    check
}

#[test]
fn a_result_too_close_to_call_is_asked_again_once_and_not_recorded() {
    let mut drill = Drill::new(pack_items("あい", false), None).unwrap();
    // Margin 5: a wrong sound that nearly won (4) is unclear; 2 is plainly fine.
    let step = drill.attempt(Some(&near("あ", "あ", 4.0)), &normal());
    assert_eq!(step.speech, "I'm not sure. I heard 「あ」. Once more?");
    assert_eq!(step.record, None);
    assert!(!step.finished);
    assert_eq!(drill.current().key, "あ");
    assert_eq!(drill.tries, 0);
    assert_eq!(drill.right, 0);
    // Once more, still unclear: it is not asked a second time; the attempt counts.
    let step = drill.attempt(Some(&near("あ", "あ", 4.0)), &normal());
    assert_eq!(step.record, Some(("あ".into(), Grade::Hard)));
    // The next item gets its own one chance; below the band it is simply right.
    let step = drill.attempt(Some(&near("い", "い", 2.0)), &normal());
    assert_eq!(step.record, Some(("い".into(), Grade::Good)));
    // Above the margin it is a miss, as before.
    let mut drill = Drill::new(pack_items("あ", false), None).unwrap();
    let step = drill.attempt(Some(&near("あ", "あ", 6.0)), &normal());
    assert!(step.speech.starts_with("Not quite"), "{}", step.speech);
}

#[test]
fn i_said_it_right_takes_a_recorded_miss_back_and_counts_it() {
    let mut drill = Drill::new(pack_items("あい", false), None).unwrap();
    assert!(!drill.disputable());
    let step = drill.attempt(Some(&said("え", "あ")), &normal());
    assert_eq!(step.record, Some(("あ".into(), Grade::Again)));
    assert!(drill.disputable());
    assert_eq!(queue(&drill), ["あR", "いR", "あT"]);
    let step = drill.command(Command::SaidRight);
    assert_eq!(step.record, Some(("あ".into(), Grade::Hard)));
    assert!(step.retract);
    assert!(
        step.speech.starts_with("Okay, counted as right."),
        "{}",
        step.speech
    );
    assert!(
        step.speech.ends_with("Read the one on the screen."),
        "{}",
        step.speech
    );
    assert_eq!(drill.current().key, "い");
    assert_eq!(queue(&drill), ["あR", "いR"], "no retry for it any more");
    assert_eq!((drill.right, drill.missed.len()), (1, 0));
    assert!(!drill.disputable());
    // Nothing left to take back.
    let step = drill.command(Command::SaidRight);
    assert_eq!(step.record, None);
    let step = drill.attempt(Some(&said("い", "い")), &normal());
    assert!(step.finished);
    assert!(step.speech.contains("2 of 2 right"), "{}", step.speech);
}

#[test]
fn i_said_it_right_after_a_hint_counts_the_attempt_or_the_practice() {
    // A word's first miss is only a hint: saying it was right records a right result.
    let mut drill = recalling_one_word();
    drill.attempt(Some(&said("ぼん", "ほん")), &normal());
    let step = drill.command(Command::SaidRight);
    assert_eq!(step.record, Some(("ほん".into(), Grade::Hard)));
    assert!(!step.retract);
    assert!(step.finished);
    assert!(step.speech.contains("1 of 1 right"), "{}", step.speech);
    // A practice miss records nothing; the practice counts as done.
    let mut drill = Drill::new(pack_items("あい", true), None).unwrap();
    drill.attempt(Some(&said("え", "あ")), &normal());
    assert!(drill.disputable());
    let step = drill.command(Command::SaidRight);
    assert_eq!(step.record, None);
    assert!(!step.retract);
    assert_eq!(drill.current().key, "い");
}

#[test]
fn i_said_it_right_still_works_after_the_miss_moved_on_even_at_the_end() {
    let mut drill = Drill::new(pack_items("あ", false), None).unwrap();
    drill.attempt(Some(&said("え", "あ")), &normal());
    // Two practice misses move on to the retry, and one more miss there ends the drill.
    for _ in 0..3 {
        drill.attempt(Some(&said("え", "あ")), &normal());
    }
    assert_eq!(drill.at, drill.steps.len(), "the drill is over");
    let step = drill.command(Command::SaidRight);
    assert_eq!(step.record, Some(("あ".into(), Grade::Hard)));
    assert!(step.retract);
    assert!(
        step.speech
            .contains("counted as right. That makes 1 of 1 right."),
        "{}",
        step.speech
    );
    assert!(!step.finished);
}

#[test]
fn the_next_set_is_offered_only_after_three_in_four_were_right() {
    let make = || {
        Drill::new(pack_items("かきくけこ", false), None)
            .unwrap()
            .planned(Some("k".into()), Vec::new())
            .then(Some("the S row".into()))
    };
    // 2 of 5 right (two skipped, one said wrong twice): not passed.
    let mut drill = make();
    drill.attempt(Some(&said("か", "か")), &normal());
    drill.attempt(Some(&said("き", "き")), &normal());
    drill.command(Command::Skip);
    drill.command(Command::Skip);
    let mut step = drill.command(Command::Skip);
    while !step.finished {
        step = drill.command(Command::Skip);
    }
    assert!(!drill.passed());
    assert!(!step.speech.contains("Next:"), "{}", step.speech);
    assert!(
        step.speech
            .contains("go over this set once more before moving on"),
        "{}",
        step.speech
    );
    // 4 of 5 right: passed, and the next row is offered.
    let mut drill = make();
    for kana in ["か", "き", "く", "け"] {
        drill.attempt(Some(&said(kana, kana)), &normal());
    }
    let step = drill.command(Command::Skip);
    assert!(drill.passed());
    assert!(step.speech.contains("Next: the S row."), "{}", step.speech);
}

#[test]
fn a_word_whose_reading_is_not_confirmed_is_said_from_its_kana_and_never_recorded() {
    let mut items = words(&["ほん"]);
    items.insert(
        0,
        DrillItem {
            key: "日本".into(),
            text: "日本".into(),
            kana: "にほん".into(),
            romaji: "nihon".into(),
            meaning: Some("Japan".into()),
            fresh: true,
            kind: Kind::Say,
            ..Default::default()
        },
    );
    let mut drill = Drill::new(items, None)
        .unwrap()
        .unverified(vec!["日本".into()]);
    let (opening, card) = drill.opening();
    assert!(
        opening.ends_with("Repeat after me: 「にほん」."),
        "{opening}"
    );
    // The card still shows the word, with its reading above, and says it is not confirmed.
    assert_eq!(card.rows[0][0].text, "日本");
    assert_eq!(card.rows[0][0].ruby.as_deref(), Some("にほん"));
    assert!(card.footer.unwrap().contains("reading not confirmed"));
    // The note names what is said, so the model says the same.
    assert!(
        drill.note().contains("「にほん」, repeat after me"),
        "{}",
        drill.note()
    );
    // The word that needs no change is said as written.
    assert_eq!(drill.said(&drill.items[1]), "ほん");
    // Repeat both, then recall: the unconfirmed one counts but is not recorded.
    drill.attempt(Some(&said("にほん", "にほん")), &normal());
    drill.attempt(Some(&said("ほん", "ほん")), &normal());
    let step = drill.attempt(Some(&said("にほん", "にほん")), &normal());
    assert_eq!(step.record, None);
    assert_eq!(drill.right, 1);
    let step = drill.attempt(Some(&said("ほん", "ほん")), &normal());
    assert_eq!(step.record, Some(("ほん".into(), Grade::Good)));
}

#[test]
fn the_note_tells_the_model_not_to_score() {
    let drill = Drill::new(kana_items(), None).unwrap();
    assert!(drill.note().contains("never score attempts yourself"));
}

#[test]
fn a_drill_saved_before_these_fields_existed_still_loads() {
    let drill = Drill::new(pack_items("あい", false), None).unwrap();
    let mut json = serde_json::to_value(&drill).unwrap();
    let fields = json.as_object_mut().unwrap();
    for key in ["miss_counts", "grey_used", "last_miss", "unverified"] {
        assert!(fields.remove(key).is_some(), "{key}");
    }
    let back: Drill = serde_json::from_value(json).unwrap();
    assert_eq!(back.current().key, "あ");
    assert!(!back.disputable());
    // A saved drill with a retry step round-trips.
    let mut drill = drill;
    drill.attempt(Some(&said("え", "あ")), &normal());
    let text = serde_json::to_string(&drill).unwrap();
    let back: Drill = serde_json::from_str(&text).unwrap();
    assert_eq!(queue(&back), ["あR", "いR", "あT"]);
    assert!(back.disputable());
}

#[test]
fn a_miss_cannot_be_taken_back_once_the_drill_is_on_another_item() {
    // The first item was shown and then moved on from; the next one is not credited for it.
    let mut drill = Drill::new(pack_items("あい", false), None).unwrap();
    drill.attempt(Some(&said("え", "あ")), &normal());
    drill.attempt(Some(&said("え", "あ")), &normal());
    drill.attempt(Some(&said("え", "あ")), &normal());
    assert_eq!(drill.current().key, "い");
    assert!(!drill.disputable());
    let step = drill.command(Command::SaidRight);
    assert_eq!(step.record, None);
    assert!(
        step.speech.starts_with("I have nothing to take back."),
        "{}",
        step.speech
    );
    assert_eq!(drill.current().key, "い");
    // Nor after a pass of the next one, nor after a fresh start of the half-done try.
    let mut drill = Drill::new(pack_items("あい", false), None).unwrap();
    drill.attempt(Some(&said("え", "あ")), &normal());
    assert!(drill.disputable());
    drill.rewind();
    assert!(!drill.disputable());
}

#[test]
fn i_dont_know_after_a_hint_leaves_nothing_to_take_back() {
    let mut drill = recalling_one_word();
    drill.attempt(Some(&said("ぼん", "ほん")), &normal());
    let step = drill.command(Command::DontKnow);
    assert_eq!(step.record, Some(("ほん".into(), Grade::Again)));
    assert!(!drill.disputable(), "no wrong and right both recorded");
    let step = drill.command(Command::SaidRight);
    assert_eq!(step.record, None);
}

#[test]
fn a_practice_miss_is_taken_back_at_its_own_step_not_at_the_next_one() {
    // Missed twice while repeating after Emily: on to the recall of the same word.
    let mut drill = Drill::new(words(&["ほん"]), None).unwrap();
    drill.attempt(Some(&said("ぼん", "ほん")), &normal());
    drill.attempt(Some(&said("ぼん", "ほん")), &normal());
    assert_eq!(drill.stage(), Stage::Recall);
    let step = drill.command(Command::SaidRight);
    assert_eq!(step.record, None);
    assert!(!step.finished);
    assert_eq!(drill.stage(), Stage::Recall, "the recall is not skipped");
}

#[test]
fn a_one_sound_word_is_not_given_away_by_its_hint_and_a_recall_does_not_name_it() {
    let item = |text: &str, romaji: &str| DrillItem {
        romaji: romaji.into(),
        ..words(&[text]).remove(0)
    };
    assert_eq!(word_hint(&item("めし", "meshi")), "It starts with 「め」.");
    assert_eq!(word_hint(&item("め", "me")), "It starts with the letter M.");
    assert_eq!(word_hint(&item("い", "i")), "It's only a vowel sound.");
    // In recall, audio that is no attempt does not say what the answer is.
    let mut drill = Drill::new(words(&["ほん"]), None).unwrap();
    drill.attempt(Some(&said("ほん", "ほん")), &normal());
    let step = drill.attempt(Some(&stray("ほん")), &normal());
    assert!(
        step.speech.starts_with("That didn't sound like an answer."),
        "{}",
        step.speech
    );
    assert!(!step.speech.contains("「ほん」"), "{}", step.speech);
}

#[test]
fn the_tip_comes_with_a_hint_that_is_followed_by_another_try() {
    // Meeting り: missed twice (no retry after the second, so no tip there) ...
    let mut drill = Drill::new(pack_items("り", true), None).unwrap();
    let step = drill.attempt(Some(&said("い", "り")), &normal());
    assert!(!step.speech.contains("Tip:"), "{}", step.speech);
    let step = drill.attempt(Some(&said("い", "り")), &normal());
    assert!(step.speech.starts_with("Let's move on"), "{}", step.speech);
    assert!(!step.speech.contains("Tip:"), "{}", step.speech);
    // ... so it is said at the first miss of the recall, when the answer is shown.
    assert_eq!(drill.stage(), Stage::Recall);
    let step = drill.attempt(Some(&said("い", "り")), &normal());
    assert!(
        step.speech
            .starts_with("Not quite. It's 「り」. Say it. Tip: Touch the tip of your tongue"),
        "{}",
        step.speech
    );
    // Said once only.
    let step = drill.attempt(Some(&said("い", "り")), &normal());
    assert!(!step.speech.contains("Tip:"), "{}", step.speech);
}

#[test]
fn a_set_that_used_up_the_days_new_kana_does_not_offer_a_next_one() {
    let make = |limited: bool| {
        Drill::new(pack_items("か", false), None)
            .unwrap()
            .planned(Some("k".into()), Vec::new())
            .then(Some("the S row".into()))
            .limited(limited)
    };
    let step = make(true).attempt(Some(&said("か", "か")), &normal());
    assert!(!step.speech.contains("Next:"), "{}", step.speech);
    assert!(
        step.speech
            .contains("all the new kana for today. Say \"again\""),
        "{}",
        step.speech
    );
    let step = make(false).attempt(Some(&said("か", "か")), &normal());
    assert!(step.speech.contains("Next: the S row."), "{}", step.speech);
}

#[test]
fn a_katakana_miss_names_the_katakana_it_sounded_like_and_logs_it_as_katakana() {
    // Met first, so the miss is practice: a hint, no answer given away.
    let mut drill = Drill::new(pack_items("ツ", true), None).unwrap();
    let step = drill.attempt(Some(&said("し", "ツ")), &normal());
    assert_eq!(step.confusion, Some(("ツ".to_owned(), "シ".to_owned())));
    assert!(
        step.speech.contains("that sounded like 「シ」, not 「ツ」"),
        "{}",
        step.speech
    );
    assert!(
        drill
            .attempt(Some(&said("つ", "ツ")), &normal())
            .confusion
            .is_none()
    );
}

#[test]
fn marked_katakana_are_met_with_their_katakana_rule_and_pair() {
    let mut drill = Drill::new(pack_items("ガギ", true), None).unwrap();
    assert_eq!(drill.stage(), Stage::Note);
    assert_eq!(
        drill.prompt(),
        "Two small marks at the top right make a softer, buzzing sound. 「カ」 becomes 「ガ」. Say okay to go on."
    );
    assert_eq!(
        drill.card(None).rows[0][0].text,
        "カキクケコ \u{2192} ガギグゲゴ"
    );
    let step = drill.hear_rule(true);
    assert!(
        step.speech
            .contains("「カ」 with the marks is 「ガ」. Say 「ガ」."),
        "{}",
        step.speech
    );
    let glyphs: Vec<(&str, Option<&str>)> = step
        .card
        .hero
        .iter()
        .map(|g| (g.text.as_str(), g.caption.as_deref()))
        .collect();
    assert_eq!(glyphs, [("カ", Some("ka")), ("ガ", Some("ga"))]);
}

#[test]
fn a_katakana_look_alike_gets_its_side_by_side_step() {
    let wanted = vec![("ツ".to_owned(), partner("シ"))];
    let mut drill = Drill::new(pack_items("アツ", false), None)
        .unwrap()
        .planned(None, wanted);
    assert_eq!(queue(&drill), ["アR", "ツR", "ツC"]);
    drill.attempt(Some(&said("あ", "ア")), &normal());
    let step = drill.attempt(Some(&said("つ", "ツ")), &normal());
    assert!(
        step.speech
            .ends_with("A quick comparison. This is 「シ」, this is 「ツ」. Say 「ツ」."),
        "{}",
        step.speech
    );
    let shown: Vec<&str> = step.card.hero.iter().map(|g| g.text.as_str()).collect();
    assert_eq!(shown, ["シ", "ツ"]);
    let step = drill.attempt(Some(&said("つ", "ツ")), &normal());
    assert_eq!(step.settled, Some(("ツ".to_owned(), "シ".to_owned())));
}

#[test]
fn every_katakana_hint_fits_two_lines() {
    for kana in crate::kana::table().katakana() {
        let hint = crate::kana::hints::shape(&kana.char);
        assert!(
            hint.as_ref().is_some_and(|h| h.chars().count() <= 70) || kana.char.chars().count() > 1,
            "{}: {hint:?}",
            kana.char
        );
    }
}

/// A dispute of one pair loosens the tuning once, three pairs at most in a drill.
#[test]
fn disputes_loosen_one_pair_once_and_three_pairs_at_most_per_drill() {
    let mut drill = Drill::new(pack_items("かきくけ", true), None).unwrap();
    let mut loosened = Vec::new();
    // Each meeting is said as あ: a wrong sound on a one-mora kana, disputed at once.
    for _ in 0..3 {
        drill.attempt(Some(&said("あ", &drill.current().kana.clone())), &normal());
        loosened.push(drill.command(Command::SaidRight).loosen);
    }
    assert_eq!(
        loosened,
        [
            Some("か>あ".to_owned()),
            Some("き>あ".to_owned()),
            Some("く>あ".to_owned())
        ]
    );
    // Recall of く, said as え: a fourth pair is over the limit of three.
    assert_eq!(drill.stage(), Stage::Recall);
    drill.attempt(Some(&said("え", "く")), &normal());
    assert_eq!(drill.command(Command::SaidRight).loosen, None);
    // The same pair again (き said as あ at its recall) is not loosened twice either.
    drill.attempt(Some(&said("あ", "き")), &normal());
    assert_eq!(drill.command(Command::SaidRight).loosen, None);
    assert!(!drill.struggling() || drill.loosened.len() >= 2);
    // A wrong length or pitch has no pair to loosen.
    let mut word = Drill::new(pack_items("かき", true), None).unwrap();
    word.attempt(Some(&said("か", "か")), &normal());
    assert_eq!(word.command(Command::SaidRight).loosen, None);
}

#[test]
fn a_drill_that_goes_badly_is_struggling_and_old_misses_still_load() {
    let mut drill = Drill::new(pack_items("かき", true), None).unwrap();
    assert!(!drill.struggling());
    drill.loosened = vec!["か>あ".into(), "き>あ".into()];
    assert!(drill.struggling());
    drill.loosened.clear();
    drill.missed = vec!["あ".into(); 5];
    assert!(drill.struggling());
    // A miss saved before tuning existed has no pair, and a drill saved before it no list.
    let old: LastMiss =
        serde_json::from_str(r#"{"key":"か","kind":"Practice","stage":"Meet"}"#).unwrap();
    assert_eq!(old.pair, None);
    let mut value = serde_json::to_value(&drill).unwrap();
    value.as_object_mut().unwrap().remove("loosened");
    let back: Drill = serde_json::from_value(value).unwrap();
    assert!(back.loosened.is_empty());
}

#[test]
fn only_a_meeting_a_recall_or_a_retry_of_at_most_two_moras_expects_a_short_answer() {
    let mut drill = Drill::new(pack_items("がぎ", true), None).unwrap();
    assert_eq!(drill.stage(), Stage::Note);
    assert!(!drill.expects_short_answer());
    drill.acknowledge();
    assert_eq!(drill.stage(), Stage::Meet);
    assert!(drill.expects_short_answer());
    // A word of up to two moras is a short answer once it is recalled, a longer one is not, and
    // neither is an English answer.
    let mut two = Drill::new(words(&["ほん"]), None).unwrap();
    assert!(!two.expects_short_answer(), "the repeat comes first");
    two.attempt(Some(&said("ほん", "ほん")), &normal());
    assert!(two.expects_short_answer());
    let mut three = Drill::new(words(&["ほんだ"]), None).unwrap();
    three.attempt(Some(&said("ほんだ", "ほんだ")), &normal());
    assert_eq!(three.stage(), Stage::Recall);
    assert!(!three.expects_short_answer());
    let mut meaning = words(&["ほん"]);
    meaning[0].kind = Kind::Mean;
    assert!(!Drill::new(meaning, None).unwrap().expects_short_answer());
    let long = Drill::new(pack_items("あ", true), None).unwrap();
    assert!(long.expects_short_answer());
    // A long mark item is two moras: still short. Three are not.
    let mut long_mark = pack_items("あ", true);
    long_mark[0].kana = "あー".into();
    assert!(
        Drill::new(long_mark.clone(), None)
            .unwrap()
            .expects_short_answer()
    );
    long_mark[0].kana = "あーあ".into();
    assert!(!Drill::new(long_mark, None).unwrap().expects_short_answer());
}

#[test]
fn the_fixed_lines_are_whole_sentences_without_kana_or_numbers() {
    let mut seen = std::collections::HashSet::new();
    for line in FIXED_LINES {
        assert!(seen.insert(*line), "{line} twice");
        assert!(line.ends_with(['.', '?', '!']), "{line}");
        assert!(
            !line.chars().any(|c| c.is_ascii_digit() || c > '\u{2fff}'),
            "{line}"
        );
    }
    for praise in PRAISE {
        assert!(FIXED_LINES.contains(&praise), "{praise}");
    }
}

#[test]
fn a_one_mora_word_is_not_tuned_or_disputed_like_a_kana() {
    let mut word = words(&["木"]);
    word[0].kana = "き".into();
    word[0].meaning = Some("tree".into());
    assert!(!word[0].is_kana());
    let mut drill = Drill::new(word, None).unwrap();
    drill.attempt(Some(&said("あ", "き")), &normal());
    assert_eq!(drill.command(Command::SaidRight).loosen, None);
    assert!(pack_items("き", true)[0].is_kana());
}

#[test]
fn a_drill_knows_its_script_from_its_set_or_its_kana() {
    use crate::kana::rows::Script;
    let hira = Drill::new(pack_items("あい", true), None).unwrap();
    assert_eq!(hira.script(), Some(Script::Hiragana));
    let kata = Drill::new(pack_items("アイ", true), None).unwrap();
    assert_eq!(kata.script(), Some(Script::Katakana));
    let mixed = Drill::new(pack_items("あイ", false), None).unwrap();
    assert_eq!(mixed.script(), None);
    let named = Drill::new(pack_items("あ", true), None)
        .unwrap()
        .planned(Some("kata-k".into()), Vec::new());
    assert_eq!(named.script(), Some(Script::Katakana));
    let word = Drill::new(words(&["ほん"]), None).unwrap();
    assert_eq!(word.script(), None);
}

/// Items asked for their meaning, already known to the learner (so only recalled).
fn meanings(list: &[(&str, &str)]) -> Vec<DrillItem> {
    list.iter()
        .map(|(text, en)| DrillItem {
            key: format!("m|{text}"),
            text: (*text).into(),
            kana: (*text).into(),
            romaji: romaji::to_romaji(text),
            meaning: Some((*en).into()),
            answers: en.split('|').map(str::to_owned).collect(),
            kind: Kind::Mean,
            ..Default::default()
        })
        .collect()
}

#[test]
fn an_english_answer_is_graded_on_the_transcript() {
    let mut drill = Drill::new(
        meanings(&[("ほん", "book|a book"), ("みず", "water")]),
        None,
    )
    .unwrap();
    assert_eq!(drill.prompt(), "What does 「ほん」 mean?");
    assert!(drill.answering_in_english());
    assert!(drill.note().contains("recall (mean)"), "{}", drill.note());
    // Nothing usable is asked again; it is not an attempt.
    let step = drill.hear_answer("", None);
    assert_eq!(step.speech, "I didn't catch that. What does 「ほん」 mean?");
    assert_eq!(step.record, None);
    // Right: an accepted answer is somewhere in what was said. The learner said it, so it is
    // not named back.
    let step = drill.hear_answer("I think it's a book.", Some(0.9));
    assert_eq!(step.record, Some(("m|ほん".into(), Grade::Good)));
    assert_eq!(step.record.as_ref().map(|r| r.1), Some(Grade::Good));
    assert!(
        step.speech.ends_with("What does 「みず」 mean?"),
        "{}",
        step.speech
    );
    assert!(!step.speech.contains("「ほん」"), "{}", step.speech);
    let step = drill.hear_answer("water", Some(0.9));
    assert_eq!(step.record, Some(("m|みず".into(), Grade::Good)));
    assert!(step.finished && step.speech.contains("2 of 2 right"));
}

#[test]
fn a_near_miss_is_asked_again_once_and_a_wrong_answer_is_named_and_helped() {
    let mut drill = Drill::new(meanings(&[("あめ", "rain")]), None).unwrap();
    let step = drill.hear_answer("train", Some(0.9));
    assert_eq!(step.speech, "I'm not sure. I heard \"train\". Once more?");
    assert_eq!(step.record, None);
    // Said right the second time: counted, but not as clean as the first would have been.
    let mut again = drill.clone();
    let step = again.hear_answer("rain", Some(0.9));
    assert_eq!(step.record, Some(("m|あめ".into(), Grade::Hard)));
    assert_eq!(step.record.as_ref().map(|r| r.1), Some(Grade::Hard));
    // The second near miss is a wrong answer: the cue, then the answer.
    let step = drill.hear_answer("train", Some(0.9));
    assert_eq!(
        step.speech,
        "I heard \"train\". Not quite. It starts with the letter R. Try again."
    );
    assert!(drill.recalling());
    let step = drill.hear_answer("snow", Some(0.9));
    assert_eq!(
        step.speech,
        "I heard \"snow\". Not quite. It means \"rain\". Say it."
    );
    assert_eq!(step.record, Some(("m|あめ".into(), Grade::Again)));
    // After the answer was shown, saying it is practice: nothing more is recorded.
    let step = drill.hear_answer("rain", Some(0.9));
    assert_eq!(step.record, None);
}

#[test]
fn a_doubtful_wrong_answer_is_asked_again_not_counted() {
    let mut drill = Drill::new(meanings(&[("あめ", "rain")]), None).unwrap();
    let step = drill.hear_answer("pen", Some(0.2));
    assert_eq!(step.speech, "I didn't catch that. What does 「あめ」 mean?");
    assert_eq!(step.record, None);
    // Twice in a row, the drill pauses instead of asking a third time.
    let step = drill.hear_answer("pen", Some(0.2));
    assert!(step.paused && step.finished);
}

#[test]
fn a_word_right_after_its_cue_is_a_hard_recall_and_a_clean_one_is_good() {
    let mut drill = recalling_one_word();
    drill.attempt(Some(&said("ぼん", "ほん")), &normal());
    let step = drill.attempt(Some(&said("ほん", "ほん")), &normal());
    assert_eq!(step.record, Some(("ほん".into(), Grade::Hard)));
    assert_eq!(step.record.as_ref().map(|r| r.1), Some(Grade::Hard));
    let mut clean = recalling_one_word();
    let step = clean.attempt(Some(&said("ほん", "ほん")), &normal());
    assert_eq!(step.record.as_ref().map(|r| r.1), Some(Grade::Good));
}

#[test]
fn a_kanji_note_starts_its_group_and_a_text_asked_twice_is_repeated_once() {
    let note = DrillItem {
        key: "k|食".into(),
        text: "食".into(),
        note: Some(Note {
            spoken: "This kanji means \"eat\".".into(),
            card: "eat · 食べる (たべる)".into(),
        }),
        fresh: true,
        ..Default::default()
    };
    let mut say = words(&["たべる"]);
    let mut read = words(&["たべる"]);
    read[0].key = "r|たべる".into();
    read[0].kind = Kind::Read;
    let mut more = words(&["のむ"]);
    more[0].key = "r|のむ".into();
    more[0].kind = Kind::Read;
    let mut items = vec![note];
    items.append(&mut say);
    items.append(&mut read);
    items.append(&mut more);
    let drill = Drill::new(items, None).unwrap();
    let stages: Vec<(usize, Stage)> = drill.steps.clone();
    assert_eq!(
        stages,
        [
            (0, Stage::Note),
            (1, Stage::Repeat),
            (3, Stage::Repeat),
            (2, Stage::Recall),
            (3, Stage::Recall),
            (1, Stage::Recall),
        ]
    );
    // The note is not asked: three items count, and it is spoken with "okay to go on".
    assert_eq!(drill.total(), 3);
    assert_eq!(
        drill.prompt(),
        "This kanji means \"eat\". Say okay to go on."
    );
    let (opening, card) = drill.opening();
    assert!(opening.starts_with("3 new words today."), "{opening}");
    assert_eq!(card.hero[0].text, "食");
}
