//! The `cards` the model sends, turned into drafts the engine can check. Errors are in plain
//! English, because the model reads them and sends the cards again.
//!
//! A card is a bare string (the text) or an object:
//! `{t, r?, en?, k?, hint?, tag?, fill?, vs?, g?, forms?, ex?}`. `t` is the text, `r` the reading
//! (the engine checks it), `en` the meaning with other accepted answers after `|`, `k` the kinds
//! (`read`, `say`, `mean`, `listen`, `cloze`, several separated by commas), `hint` a cue, `tag`
//! the topic. A cloze has `＿` in its text and the word that fills it in `fill`. `vs` is a word it
//! is mixed up with, to hear side by side. `g` is the group of a verb or adjective (see
//! [`Group`]) and `forms` the forms to make from it. A kanji card also has `ex`, its example words
//! as `"食べる|to eat"`.

use serde_json::{Value, json};

use super::{BLANK, Kind};
use crate::curriculum::grammar::{Form, Group};

/// The most cards one call may bring.
pub const MAX_CARDS: usize = 12;

/// The longest text, meaning or hint, in characters.
const MAX_TEXT: usize = 80;
const MAX_HINT: usize = 240;

/// A card as the model wrote it, before the reading is checked.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Draft {
    /// The text.
    pub text: String,
    /// The reading the model gave, if any.
    pub reading: Option<String>,
    /// The accepted English answers.
    pub en: Vec<String>,
    /// How the card is practised.
    pub kinds: Vec<Kind>,
    /// A cue or a memory aid.
    pub hint: Option<String>,
    /// The topic.
    pub tag: Option<String>,
    /// The word that fills the blank of a cloze.
    pub fill: Option<String>,
    /// A word this one is mixed up with: they are heard side by side.
    pub vs: Option<String>,
    /// The group of a verb or adjective, and the forms to make from it.
    pub conjugate: Option<(Group, Vec<Form>)>,
    /// Example words (a kanji card): each is a card of its own.
    pub examples: Vec<Draft>,
}

/// Parse `cards`. `Err` says what to fix.
pub fn drafts(cards: &Value) -> Result<Vec<Draft>, String> {
    let list = cards
        .as_array()
        .filter(|list| !list.is_empty())
        .ok_or("`cards` must be a list of cards: {t, r?, en?, k?, hint?, tag?}")?;
    if list.len() > MAX_CARDS {
        return Err(format!("Send at most {MAX_CARDS} cards at a time."));
    }
    list.iter()
        .enumerate()
        .map(|(i, card)| draft(card).map_err(|why| format!("card {}: {why}", i + 1)))
        .collect()
}

/// One card.
fn draft(card: &Value) -> Result<Draft, String> {
    let bare;
    let object = match card {
        Value::String(text) => {
            bare = json!({ "t": text });
            bare.as_object()
        }
        other => other.as_object(),
    }
    .ok_or("a card is a text or an object")?;
    let field = |name: &str| {
        object
            .get(name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let text = field("t").ok_or("`t` (the text) is required")?;
    let en = answers(field("en").unwrap_or_default());
    let fill = field("fill");
    let draft = Draft {
        text: text.to_owned(),
        reading: field("r").map(str::to_owned),
        kinds: kinds_of(object.get("k"), !en.is_empty(), fill.is_some())?,
        en,
        hint: field("hint").map(str::to_owned),
        tag: field("tag").map(str::to_owned),
        fill: fill.map(str::to_owned),
        vs: field("vs").map(str::to_owned),
        conjugate: conjugation(field("g"), object.get("forms"))?,
        examples: example_words(object.get("ex"))?,
    };
    draft.check()?;
    Ok(draft)
}

impl Draft {
    /// What a card must satisfy besides being well formed: sizes, a meaning where a kind asks for
    /// one, and a cloze that has its blank and its word.
    fn check(&self) -> Result<(), String> {
        let long = |what: &str, value: &str, max: usize| {
            (value.chars().count() > max)
                .then(|| format!("`{what}` is longer than {max} characters"))
        };
        let text = &self.text;
        if let Some(why) = [
            long("t", text, MAX_TEXT),
            self.hint.as_deref().and_then(|h| long("hint", h, MAX_HINT)),
        ]
        .into_iter()
        .flatten()
        .next()
        {
            return Err(why);
        }
        let needs_en = self.kinds.iter().any(|k| k.spec().needs_en) || self.conjugate.is_some();
        if self.en.is_empty() && needs_en {
            return Err(format!(
                "「{text}」 is practised from its meaning: add `en`"
            ));
        }
        let cloze = self.kinds.contains(&Kind::Cloze);
        if cloze && (text.matches(BLANK).count() != 1 || self.fill.is_none()) {
            return Err(format!(
                "「{text}」 is a cloze: write one {BLANK} where the word goes in `t`, and the word in `fill`"
            ));
        }
        if cloze && (self.kinds.len() > 1 || self.conjugate.is_some()) {
            return Err(
                "a cloze is only a cloze: send it with k=cloze alone, with no `g`".to_owned(),
            );
        }
        if self.fill.is_some() && !cloze {
            return Err("`fill` is only for a cloze (k=cloze)".to_owned());
        }
        Ok(())
    }
}

/// The accepted answers of `en`: `eat|to eat` is two.
fn answers(en: &str) -> Vec<String> {
    en.split('|')
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The names in `value` (a name, a list of names, or `a,b`), each turned into what it names by
/// `parse`, with no repeats. `field` is what the error calls it.
fn named<T: PartialEq>(
    value: Option<&Value>,
    field: &str,
    parse: impl Fn(&str) -> Result<T, String>,
) -> Result<Vec<T>, String> {
    let names: Vec<&str> = match value {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(names)) => names.split(',').collect(),
        Some(Value::Array(list)) => list.iter().filter_map(Value::as_str).collect(),
        Some(_) => return Err(format!("`{field}` is a name or a list of names")),
    };
    let mut found = Vec::new();
    for name in names.iter().filter(|n| !n.trim().is_empty()) {
        let one = parse(name)?;
        if !found.contains(&one) {
            found.push(one);
        }
    }
    Ok(found)
}

/// The kinds named by `k`. With none named a card with a `fill` is a cloze, one with a meaning is
/// said and one without is read.
fn kinds_of(k: Option<&Value>, has_meaning: bool, has_fill: bool) -> Result<Vec<Kind>, String> {
    let mut kinds = named(k, "k", |name| {
        Kind::parse(name)
            .ok_or_else(|| format!("unknown kind `{}`: use {}", name.trim(), Kind::names()))
    })?;
    if kinds.is_empty() {
        kinds.push(match (has_fill, has_meaning) {
            (true, _) => Kind::Cloze,
            (false, true) => Kind::Say,
            (false, false) => Kind::Read,
        });
    }
    Ok(kinds)
}

/// The group (`g`) and the forms of a verb or adjective: all four forms unless `forms` names some.
fn conjugation(
    group: Option<&str>,
    forms: Option<&Value>,
) -> Result<Option<(Group, Vec<Form>)>, String> {
    let Some(name) = group else {
        return Ok(None);
    };
    let group = Group::parse(name)
        .ok_or_else(|| format!("unknown group `{name}`: `g` is one of {}", Group::names()))?;
    let mut forms = named(forms, "forms", |name| {
        Form::parse(name)
            .ok_or_else(|| format!("unknown form `{}`: use {}", name.trim(), Form::names()))
    })?;
    if forms.is_empty() {
        forms = Form::ALL.to_vec();
    }
    Ok(Some((group, forms)))
}

/// The example words of a kanji card: `"食べる|to eat"` each.
fn example_words(ex: Option<&Value>) -> Result<Vec<Draft>, String> {
    let Some(list) = ex.filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let list = list
        .as_array()
        .ok_or("`ex` is a list of \"word|meaning\"")?;
    list.iter()
        .map(|word| {
            let word = word.as_str().ok_or("`ex` is a list of \"word|meaning\"")?;
            let (text, en) = word.split_once('|').unwrap_or((word, ""));
            // Read, and when the word comes with its meaning, said what it means too.
            let kinds = if en.trim().is_empty() {
                "read"
            } else {
                "read,mean"
            };
            draft(&json!({ "t": text, "en": en, "k": kinds }))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_bare_text_is_read_and_a_text_with_a_meaning_is_said() {
        let parsed = drafts(&json!(["あめ", {"t": "雨", "en": "rain|the rain"}])).unwrap();
        assert_eq!(parsed[0].kinds, [Kind::Read]);
        assert_eq!(parsed[1].kinds, [Kind::Say]);
        assert_eq!(parsed[1].en, ["rain", "the rain"]);
    }

    #[test]
    fn kinds_come_as_a_name_a_list_or_commas() {
        for k in [
            json!("say,read"),
            json!(["say", "read"]),
            json!(" Say , read "),
        ] {
            let parsed = drafts(&json!([{"t": "雨", "en": "rain", "k": k}])).unwrap();
            assert_eq!(parsed[0].kinds, [Kind::Say, Kind::Read]);
        }
    }

    #[test]
    fn a_kanji_card_carries_its_example_words() {
        let parsed = drafts(&json!([{"t": "食", "en": "eat", "k": "read", "ex": ["食べる|to eat|eat", "食事|meal"]}])).unwrap();
        let words = &parsed[0].examples;
        assert_eq!(words.len(), 2);
        assert_eq!(words[0].text, "食べる");
        assert_eq!(words[0].en, ["to eat", "eat"]);
        assert_eq!(words[0].kinds, [Kind::Read, Kind::Mean]);
        assert_eq!(words[1].kinds, [Kind::Read, Kind::Mean]);
    }

    #[test]
    fn mistakes_are_explained_in_plain_english() {
        let why = |cards: Value| drafts(&cards).unwrap_err();
        assert!(why(json!([])).contains("list of cards"));
        assert!(why(json!("あめ")).contains("list of cards"));
        assert_eq!(
            why(json!([{"en": "rain"}])),
            "card 1: `t` (the text) is required"
        );
        assert!(why(json!(["あ", {"t": "雨", "k": "say"}])).starts_with("card 2: 「雨」"));
        assert!(
            why(json!([{"t": "雨", "en": "rain", "k": "echo"}]))
                .contains("use read, say, mean, listen or cloze")
        );
        assert!(why(json!([{"t": "雨", "k": 3}])).contains("`k` is a name or a list"));
        let many: Vec<Value> = (0..=MAX_CARDS).map(|i| json!(format!("あ{i}"))).collect();
        assert!(why(Value::Array(many)).contains("at most 12"));
        assert!(why(json!([{"t": "あ".repeat(81)}])).contains("longer than 80"));
    }

    #[test]
    fn a_card_with_a_fill_is_a_cloze_and_must_have_its_blank() {
        let cards = json!([{"t": "私は＿を食べます", "fill": "りんご", "en": "I eat an apple"}]);
        let parsed = drafts(&cards).unwrap();
        assert_eq!(parsed[0].kinds, [Kind::Cloze]);
        assert_eq!(parsed[0].fill.as_deref(), Some("りんご"));
        let why = |card: Value| drafts(&json!([card])).unwrap_err();
        assert!(
            why(json!({"t": "私は食べます", "fill": "りんご", "en": "x"})).contains("is a cloze")
        );
        assert!(why(json!({"t": "私は＿食べます", "k": "cloze", "en": "x"})).contains("`fill`"));
        assert!(why(json!({"t": "私は＿", "fill": "りんご"})).contains("add `en`"));
        assert!(
            why(json!({"t": "私は＿", "fill": "りんご", "en": "x", "k": "cloze,say"}))
                .contains("only a cloze")
        );
        assert!(why(json!({"t": "＿は＿です", "fill": "私", "en": "x"})).contains("write one ＿"));
        assert!(
            why(json!({"t": "私は＿", "fill": "りんご", "en": "x", "g": "godan"}))
                .contains("only a cloze")
        );
        assert!(
            why(json!({"t": "りんご", "fill": "り", "en": "x", "k": "say"}))
                .contains("only for a cloze")
        );
    }

    #[test]
    fn a_group_asks_for_all_four_forms_unless_some_are_named() {
        let parsed = drafts(&json!([
            {"t": "食べる", "en": "eat", "g": "Ichidan"},
            {"t": "飲む", "en": "drink", "g": "godan", "forms": "te, ta"},
            {"t": "行く", "en": "go", "g": "godan", "forms": ["nai"], "vs": "いく"},
        ]))
        .unwrap();
        assert_eq!(
            parsed[0].conjugate,
            Some((Group::Ichidan, Form::ALL.to_vec()))
        );
        assert_eq!(
            parsed[1].conjugate,
            Some((Group::Godan, vec![Form::Te, Form::Ta]))
        );
        assert_eq!(parsed[2].conjugate, Some((Group::Godan, vec![Form::Nai])));
        assert_eq!(parsed[2].vs.as_deref(), Some("いく"));
        let why = |card: Value| drafts(&json!([card])).unwrap_err();
        assert!(why(json!({"t": "食べる", "en": "eat", "g": "verb"})).contains("godan, ichidan"));
        assert!(
            why(json!({"t": "食べる", "en": "eat", "g": "godan", "forms": "can"}))
                .contains("use masu, te, nai, ta")
        );
        assert!(why(json!({"t": "食べる", "g": "godan"})).contains("add `en`"));
    }
}
