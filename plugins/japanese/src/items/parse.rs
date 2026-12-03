//! The `cards` the model sends, turned into drafts the engine can check. Errors are in plain
//! English, because the model reads them and sends the cards again.
//!
//! A card is a bare string (the text) or an object:
//! `{t, r?, en?, k?, hint?, tag?, ex?}`. `t` is the text, `r` the reading (the engine checks it),
//! `en` the meaning with other accepted answers after `|`, `k` the kinds (`read`, `say`, `mean`,
//! several separated by commas), `hint` a cue, `tag` the topic. A kanji card also has `ex`, its
//! example words as `"食べる|to eat"`.

use serde_json::Value;

use super::Kind;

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
    if let Some(text) = card.as_str() {
        return draft_of(text, None, None, None, None, None, None);
    }
    let object = card.as_object().ok_or("a card is a text or an object")?;
    let field = |name: &str| object.get(name).and_then(Value::as_str);
    draft_of(
        field("t").unwrap_or_default(),
        field("r"),
        field("en"),
        object.get("k"),
        field("hint"),
        field("tag"),
        object.get("ex"),
    )
}

/// A card from its parts.
fn draft_of(
    text: &str,
    reading: Option<&str>,
    en: Option<&str>,
    kinds: Option<&Value>,
    hint: Option<&str>,
    tag: Option<&str>,
    examples: Option<&Value>,
) -> Result<Draft, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("`t` (the text) is required".to_owned());
    }
    let long = |what: &str, value: &str, max: usize| {
        (value.chars().count() > max).then(|| format!("`{what}` is longer than {max} characters"))
    };
    let en = answers(en.unwrap_or_default());
    let kinds = kinds_of(kinds, !en.is_empty())?;
    if let Some(why) = [
        long("t", text, MAX_TEXT),
        hint.and_then(|h| long("hint", h, MAX_HINT)),
    ]
    .into_iter()
    .flatten()
    .next()
    {
        return Err(why);
    }
    if en.is_empty() && kinds.iter().any(|k| k.spec().needs_en) {
        return Err(format!(
            "「{text}」 is practised from its meaning: add `en`"
        ));
    }
    Ok(Draft {
        text: text.to_owned(),
        reading: reading
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .map(str::to_owned),
        en,
        kinds,
        hint: hint
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .map(str::to_owned),
        tag: tag
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_owned),
        examples: example_words(examples)?,
    })
}

/// The accepted answers of `en`: `eat|to eat` is two.
fn answers(en: &str) -> Vec<String> {
    en.split('|')
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The kinds named by `k` (a name, a list, or `say,read`). With none named a card with a
/// meaning is said and one without is read.
fn kinds_of(k: Option<&Value>, has_meaning: bool) -> Result<Vec<Kind>, String> {
    let names: Vec<String> = match k {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(names)) => names.split(',').map(str::to_owned).collect(),
        Some(Value::Array(list)) => list
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        Some(_) => return Err("`k` is a kind or a list of kinds".to_owned()),
    };
    let mut kinds = Vec::new();
    for name in names.iter().filter(|n| !n.trim().is_empty()) {
        let kind = Kind::parse(name)
            .ok_or_else(|| format!("unknown kind `{}`: use read, say or mean", name.trim()))?;
        if !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    if kinds.is_empty() {
        kinds.push(if has_meaning { Kind::Say } else { Kind::Read });
    }
    Ok(kinds)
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
            draft_of(
                text,
                None,
                Some(en),
                Some(&Value::from(kinds)),
                None,
                None,
                None,
            )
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
            why(json!([{"t": "雨", "en": "rain", "k": "listen"}]))
                .contains("use read, say or mean")
        );
        assert!(why(json!([{"t": "雨", "k": 3}])).contains("`k` is a kind"));
        let many: Vec<Value> = (0..=MAX_CARDS).map(|i| json!(format!("あ{i}"))).collect();
        assert!(why(Value::Array(many)).contains("at most 12"));
        assert!(why(json!([{"t": "あ".repeat(81)}])).contains("longer than 80"));
    }
}
