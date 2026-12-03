//! Tests of the kinds of step that came after the first three (listen, cloze), the side-by-side
//! step for two words, the pause advice of a repeat, and a drill that cannot listen.

use super::*;
use crate::config::Strictness;
use crate::items::Kind;
use crate::score::ctc::tests::{paced, speaking};
use crate::score::fake::Fake;
use crate::score::{Check, Checker, Limits};

fn normal() -> Limits {
    Strictness::Normal.limits()
}

/// A check as the scorer gives it for `item` when the learner says `spoken`, scored against
/// everything that is right for the step.
fn heard(item: &DrillItem, spoken: &str) -> Check {
    Fake::saying(spoken)
        .check_any(&[], &item.targets(), &normal())
        .unwrap()
}

fn cloze(fresh: bool) -> DrillItem {
    DrillItem {
        key: "c|私は＿を食べます".into(),
        text: "私は＿を食べます".into(),
        kana: "わたしはりんごをたべます".into(),
        romaji: "watashiwaringoowotabemasu".into(),
        meaning: Some("I eat an apple".into()),
        answers: vec!["I eat an apple".into()],
        kind: Kind::Cloze,
        fresh,
        blank: Some(Blank {
            filled: "私はりんごを食べます".into(),
            fill: Fill {
                text: "りんご".into(),
                kana: "りんご".into(),
            },
        }),
        ..DrillItem::default()
    }
}

fn listen(text: &str, en: &str) -> DrillItem {
    DrillItem {
        key: format!("l|{text}"),
        text: text.into(),
        kana: text.into(),
        romaji: romaji::to_romaji(text),
        meaning: Some(en.into()),
        answers: en.split('|').map(str::to_owned).collect(),
        kind: Kind::Listen,
        ..DrillItem::default()
    }
}

fn word(text: &str) -> DrillItem {
    DrillItem {
        key: text.into(),
        text: text.into(),
        kana: text.into(),
        romaji: romaji::to_romaji(text),
        meaning: Some(format!("meaning of {text}")),
        kind: Kind::Say,
        ..DrillItem::default()
    }
}

fn fresh(item: DrillItem) -> DrillItem {
    DrillItem {
        fresh: true,
        ..item
    }
}

/// A cloze with a particle for its blank: 私＿りんごを食べます, where は is said わ.
fn particle_cloze() -> DrillItem {
    let mut item = cloze(false);
    item.key = "c|私＿りんごを食べます".into();
    item.text = "私＿りんごを食べます".into();
    item.blank = Some(Blank {
        filled: "私はりんごを食べます".into(),
        fill: Fill {
            text: "は".into(),
            kana: "わ".into(),
        },
    });
    item
}

#[test]
fn a_cloze_shows_its_blank_and_meaning_and_asks_for_the_word() {
    let drill = Drill::new(vec![cloze(false)], None).unwrap();
    assert_eq!(
        drill.prompt(),
        "Fill in the blank. It means \"I eat an apple\"."
    );
    let card = drill.card(None);
    assert_eq!(card.title, "Fill the blank");
    let shown: Vec<&str> = card.rows.iter().map(|r| r[0].text.as_str()).collect();
    assert_eq!(shown, ["私は＿を食べます", "I eat an apple"]);
    // Every sound to listen for, scored in one run: the sentence (to know it was said), the word.
    let item = drill.current();
    let targets: Vec<&str> = item.targets().iter().map(|t| t.kana).collect();
    assert_eq!(targets, ["わたしはりんごをたべます", "りんご"]);
    assert_eq!(item.cue_kana(), "りんご");
    // A short word is the answer, so the learner is not cut off, but is not rushed either.
    assert!(!drill.expects_short_answer());
    let drill = Drill::new(vec![particle_cloze()], None).unwrap();
    assert!(drill.expects_short_answer(), "the particle is one mora");
}

#[test]
fn the_word_is_the_answer_and_is_recorded() {
    let mut drill = Drill::new(vec![cloze(false)], None).unwrap();
    let check = heard(drill.current(), "りんご");
    let step = drill.attempt(Some(&check), &normal());
    assert_eq!(
        step.record,
        Some(("c|私は＿を食べます".into(), Grade::Good)),
        "{}",
        step.speech
    );
    assert!(
        step.speech.contains("「わたしはりんごをたべます」"),
        "{}",
        step.speech
    );
}

#[test]
fn the_whole_sentence_is_not_the_answer_even_with_a_wrong_particle_in_it() {
    for spoken in [
        "わたしはりんごをたべます",
        // が for は: no wrong sound is listed for it, so the sentence would have passed.
        "わたしがりんごをたべます",
    ] {
        let mut drill = Drill::new(vec![particle_cloze()], None).unwrap();
        let check = heard(drill.current(), spoken);
        let step = drill.attempt(Some(&check), &normal());
        assert_eq!(
            step.speech, "Just the missing word. Fill in the blank. It means \"I eat an apple\".",
            "{spoken}"
        );
        assert_eq!((step.record, drill.tries), (None, 0), "{spoken}");
        assert_eq!(drill.right, 0);
        // The word then is the answer.
        let step = drill.attempt(Some(&heard(drill.current(), "わ")), &normal());
        assert_eq!(step.record.map(|r| r.1), Some(Grade::Good), "{spoken}");
    }
}

#[test]
fn a_particle_blank_is_said_as_it_sounds() {
    let mut drill = Drill::new(vec![particle_cloze()], None).unwrap();
    let step = drill.command(Command::DontKnow);
    assert!(
        step.speech
            .contains("It's 「わ」: 「わたしはりんごをたべます」."),
        "{}",
        step.speech
    );
    // The first sound is not given away for one mora, and not as "ha" either.
    let mut drill = Drill::new(vec![particle_cloze()], None).unwrap();
    let check = heard(drill.current(), "あ");
    let step = drill.attempt(Some(&check), &normal());
    assert!(
        step.speech.contains("It starts with the letter W."),
        "{}",
        step.speech
    );
}

#[test]
fn a_wrong_word_is_helped_with_its_first_sound_then_shown_with_the_sentence() {
    let mut drill = Drill::new(vec![cloze(false)], None).unwrap();
    let check = heard(drill.current(), "りんぐ");
    let step = drill.attempt(Some(&check), &normal());
    assert!(
        step.speech.contains("It starts with 「り」."),
        "{}",
        step.speech
    );
    assert_eq!(step.record, None);
    let step = drill.attempt(Some(&check), &normal());
    assert!(
        step.speech
            .contains("It's 「りんご」: 「わたしはりんごをたべます」."),
        "{}",
        step.speech
    );
    assert_eq!(
        step.record,
        Some(("c|私は＿を食べます".into(), Grade::Again))
    );
    // The answer is on the card now, with the blank filled and its reading above.
    assert_eq!(step.card.rows[0][0].text, "私はりんごを食べます");
    // After the answer was shown, the learner may say the whole sentence to copy it.
    let step = drill.attempt(
        Some(&heard(drill.current(), "わたしはりんごをたべます")),
        &normal(),
    );
    assert_ne!(
        step.speech.split(' ').next(),
        Some("Just"),
        "{}",
        step.speech
    );
}

#[test]
fn a_cloze_is_not_repeated_first_because_that_would_say_the_blank() {
    let drill = Drill::new(vec![cloze(true)], None).unwrap();
    let stages: Vec<Stage> = drill.steps.iter().map(|s| s.1).collect();
    assert_eq!(stages, [Stage::Recall]);
    let mixed = Drill::new(vec![fresh(word("ほん")), cloze(true)], None).unwrap();
    let stages: Vec<Stage> = mixed.steps.iter().map(|s| s.1).collect();
    assert_eq!(stages, [Stage::Repeat, Stage::Recall, Stage::Recall]);
}

#[test]
fn a_listen_card_hides_the_text_and_is_answered_in_english() {
    let mut drill = Drill::new(vec![listen("ほん", "book|a book")], None).unwrap();
    assert_eq!(drill.prompt(), "Listen: 「ほん」. What does it mean?");
    assert!(drill.answering_in_english());
    let card = drill.card(None);
    assert_eq!(card.title, "Listen");
    assert!(
        card.rows.iter().flatten().all(|s| !s.text.contains("ほん")),
        "{card:?}"
    );
    // A wrong answer is helped with the first letter; the right one after help counts as Hard.
    let step = drill.hear_answer("pen", Some(0.9));
    assert!(
        step.speech.contains("It starts with the letter B."),
        "{}",
        step.speech
    );
    let step = drill.hear_answer("a book", Some(0.9));
    assert_eq!(step.record, Some(("l|ほん".into(), Grade::Hard)));
}

#[test]
fn the_kinds_of_a_group_are_asked_easiest_first() {
    let items = vec![
        fresh(word("ほん")),
        fresh(cloze(true)),
        fresh(listen("みず", "water")),
    ];
    let drill = Drill::new(items, None).unwrap();
    let asked: Vec<Kind> = drill
        .steps
        .iter()
        .filter(|(_, stage)| *stage == Stage::Recall)
        .map(|&(i, _)| drill.items[i].kind)
        .collect();
    assert_eq!(asked, [Kind::Listen, Kind::Cloze, Kind::Say]);
}

#[test]
fn every_kind_leads_in_with_a_fixed_line() {
    for kind in Kind::ALL {
        assert!(
            FIXED_LINES.contains(&kind.spec().lead_in),
            "{}",
            kind.spec().name
        );
    }
    for line in [
        "Fill in the blank.",
        "What does it mean?",
        "I can't check repeats by ear, so I only listen.",
    ] {
        assert!(FIXED_LINES.contains(&line), "{line}");
    }
}

/// Two words that are mixed up, to be heard side by side after the group they come in.
fn pair_drill() -> Drill {
    let items = vec![fresh(word("おばあさん")), fresh(word("おじさん"))];
    Drill::new(items, None)
        .unwrap()
        .planned(None, vec![("おばあさん".into(), word("おばさん"))])
}

#[test]
fn two_words_mixed_up_are_heard_side_by_side_and_the_second_is_said() {
    let mut drill = pair_drill();
    let stages: Vec<Stage> = drill.steps.iter().map(|s| s.1).collect();
    assert_eq!(
        stages,
        [
            Stage::Repeat,
            Stage::Repeat,
            Stage::Recall,
            Stage::Recall,
            Stage::Contrast
        ]
    );
    for word in ["おばあさん", "おじさん", "おばあさん", "おじさん"] {
        let check = heard(drill.current(), word);
        drill.attempt(Some(&check), &normal());
    }
    assert_eq!(drill.stage(), Stage::Contrast);
    assert_eq!(
        drill.prompt(),
        "This is 「おばさん」, this is 「おばあさん」. Say 「おばあさん」."
    );
    let card = drill.card(None);
    assert_eq!(card.title, "Compare");
    let shown: Vec<&str> = card.rows.iter().map(|r| r[0].text.as_str()).collect();
    assert_eq!(shown, ["おばさん", "おばあさん"]);
    let check = heard(drill.current(), "おばあさん");
    let step = drill.attempt(Some(&check), &normal());
    assert_eq!(step.record, None, "a side-by-side step is never recorded");
    assert_eq!(step.settled, Some(("おばあさん".into(), "おばさん".into())));
    assert!(step.finished);
}

const SENTENCE: &str = "わたしはりんごをたべます";

/// `text` said right at a human pace, with `stretch` more frames after one mora.
fn paced_same(text: &str, stretch: Option<(usize, usize)>) -> Check {
    paced(text, text, stretch)
}

#[test]
fn a_repeat_with_a_pause_in_it_is_asked_once_more_in_one_breath_and_never_recorded() {
    let mut drill = Drill::new(vec![fresh(word(SENTENCE))], None).unwrap();
    let paused = paced_same(SENTENCE, Some((3, 30)));
    let step = drill.attempt(Some(&paused), &normal());
    assert_eq!(
        step.speech,
        "You paused after 「は」; try it in one breath: 「わたしはりんごをたべます」."
    );
    assert_eq!((drill.stage(), step.record), (Stage::Repeat, None));
    // The second time it is let through, whatever it sounds like.
    let step = drill.attempt(Some(&paused), &normal());
    assert_eq!(drill.stage(), Stage::Recall, "{}", step.speech);
    assert_eq!(step.record, None);
    // An even one is let through at once.
    let mut drill = Drill::new(vec![fresh(word(SENTENCE))], None).unwrap();
    drill.attempt(Some(&paced_same(SENTENCE, None)), &normal());
    assert_eq!(drill.stage(), Stage::Recall);
}

#[test]
fn the_pause_is_only_judged_on_a_repeat_of_a_sentence() {
    // The recall of the same sentence: sounds are graded, the timing is not.
    let mut drill = Drill::new(vec![word(SENTENCE)], None).unwrap();
    let step = drill.attempt(Some(&paced_same(SENTENCE, Some((3, 30)))), &normal());
    assert!(step.record.is_some(), "{}", step.speech);
    // A short word has no middle to pause in.
    let mut drill = Drill::new(vec![fresh(word("たべます"))], None).unwrap();
    drill.attempt(Some(&paced_same("たべます", Some((1, 30)))), &normal());
    assert_eq!(drill.stage(), Stage::Recall);
}

#[test]
fn a_drill_that_cannot_listen_says_so_once_for_its_repeats_and_asks_for_the_learners_word() {
    let items = vec![fresh(word("ほん")), fresh(word("みず"))];
    let mut drill = Drill::new(items, None).unwrap().listening(false);
    assert!(drill.is_unscored());
    let step = drill.self_check(None);
    assert!(
        step.speech
            .starts_with("Okay. I can't check repeats by ear, so I only listen."),
        "{}",
        step.speech
    );
    let step = drill.self_check(None);
    assert!(
        !step.speech.contains("I can't check repeats"),
        "{}",
        step.speech
    );
    // Now the recalls: the answer is shown and the learner says whether they got it.
    let step = drill.self_check(None);
    assert!(step.speech.contains("Did you get it?"), "{}", step.speech);
    let step = drill.self_check(Some(true));
    assert_eq!(step.record, Some(("ほん".into(), Grade::Hard)));
    // The same drill picked up where something can listen grades by ear again.
    assert!(!drill.listening(true).is_unscored());
}

#[test]
fn the_pause_is_said_once_for_an_item_and_not_at_a_comma() {
    // Said once: asked again, and then let through however it sounds.
    let mut drill = Drill::new(vec![fresh(word(SENTENCE))], None).unwrap();
    let paused = paced_same(SENTENCE, Some((3, 30)));
    drill.attempt(Some(&paused), &normal());
    assert!(drill.pause_advised);
    assert_eq!(drill.tries, 0, "it is no miss");
    drill.attempt(Some(&paused), &normal());
    assert_eq!(drill.stage(), Stage::Recall);
    // A stop where the sentence has a comma is where a person stops.
    let mut item = fresh(word(SENTENCE));
    item.text = "わたしは、りんごをたべます".into();
    item.key = item.text.clone();
    let mut drill = Drill::new(vec![item], None).unwrap();
    let step = drill.attempt(Some(&paced_same(SENTENCE, Some((3, 30)))), &normal());
    assert_eq!(drill.stage(), Stage::Recall, "{}", step.speech);
}

#[test]
fn another_word_of_the_deck_said_in_a_recall_is_a_miss_that_names_it() {
    let mut drill = Drill::new(vec![word("おばさん")], None).unwrap();
    // The scorer heard とけい, which is not an attempt at おばさん at all.
    let check = ctc::check(&speaking("とけい"), &ctc::to_hiragana("おばさん"));
    assert_eq!(check.verdict(&normal()), crate::score::Verdict::Unrelated);
    drill.mixed_with(Some("とけい".into()));
    let step = drill.attempt(Some(&check), &normal());
    assert!(
        step.speech
            .starts_with("That was 「とけい」. Not quite. It starts with 「お」."),
        "{}",
        step.speech
    );
    assert_eq!(drill.unrelated_run, 0, "it was an attempt");
    // Without a word of the deck it is still just not an answer.
    let mut drill = Drill::new(vec![word("おばさん")], None).unwrap();
    let step = drill.attempt(Some(&check), &normal());
    assert!(
        step.speech.starts_with("That didn't sound like an answer."),
        "{}",
        step.speech
    );
}

#[test]
fn a_mix_up_is_logged_once_for_each_target_in_a_drill() {
    let mut drill = Drill::new(vec![word("おばさん")], None).unwrap();
    assert!(drill.first_mixup("おばさん"));
    assert!(!drill.first_mixup("おばさん"));
    assert!(drill.first_mixup("か"));
}
