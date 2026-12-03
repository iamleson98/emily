//! Conjugations by rule: the ます, て, ない and た forms of a verb or an adjective, from its
//! dictionary form and the group the model says it belongs to.
//!
//! The rules work on one string at a time, so the same function gives the written form (食べる →
//! 食べます) and its reading (たべる → たべます). The engine never trusts a generated form: the
//! dealer checks each one against the voice's dictionary and drops what it does not read the same
//! way (see `curriculum::cards`).

/// The kinds of word that conjugate alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    /// A verb in る whose stem does not change (食べる).
    Ichidan,
    /// A verb whose last kana changes row (書く, 読む).
    Godan,
    /// する, 来る and the verbs made with them (勉強する).
    Irregular,
    /// An adjective in い (大きい).
    IAdjective,
    /// A word that takes な (きれい).
    NaAdjective,
}

/// The forms that can be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Form {
    /// The polite form: 食べます (an adjective: 大きいです).
    Masu,
    /// The て form: 食べて.
    Te,
    /// The plain negative: 食べない.
    Nai,
    /// The plain past: 食べた.
    Ta,
}

/// Everything the rules need to know about a form, in one row.
#[derive(Debug, Clone, Copy)]
pub struct FormSpec {
    /// The name the model uses.
    pub name: &'static str,
    /// What the English of a card calls it.
    pub label: &'static str,
    /// What it adds to the stem of a verb.
    pub ending: &'static str,
    /// What it adds to a word that takes な.
    pub na_ending: &'static str,
}

impl Group {
    /// The names the model uses, with the group each stands for.
    const NAMES: [(&'static str, Group); 5] = [
        ("godan", Group::Godan),
        ("ichidan", Group::Ichidan),
        ("irregular", Group::Irregular),
        ("i-adj", Group::IAdjective),
        ("na-adj", Group::NaAdjective),
    ];

    /// The group named `name`, in any case.
    pub fn parse(name: &str) -> Option<Self> {
        let name = name.trim().to_lowercase();
        Self::NAMES
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, g)| *g)
    }

    /// The names of the groups, for a message to the model.
    pub fn names() -> String {
        let names: Vec<&str> = Self::NAMES.iter().map(|(n, _)| *n).collect();
        names.join(", ")
    }
}

impl Form {
    /// Every form, in the order they are taught.
    pub const ALL: [Form; 4] = [Form::Masu, Form::Te, Form::Nai, Form::Ta];

    /// The table row of this form.
    pub const fn spec(self) -> FormSpec {
        match self {
            Self::Masu => FormSpec {
                name: "masu",
                label: "polite",
                ending: "ます",
                na_ending: "です",
            },
            Self::Te => FormSpec {
                name: "te",
                label: "te-form",
                ending: "て",
                na_ending: "で",
            },
            Self::Nai => FormSpec {
                name: "nai",
                label: "negative",
                ending: "ない",
                na_ending: "ではない",
            },
            Self::Ta => FormSpec {
                name: "ta",
                label: "past",
                ending: "た",
                na_ending: "だった",
            },
        }
    }

    /// The form named `name`, in any case.
    pub fn parse(name: &str) -> Option<Self> {
        let name = name.trim().to_lowercase();
        Self::ALL.into_iter().find(|f| f.spec().name == name)
    }

    /// The names of the forms, for a message to the model.
    pub fn names() -> String {
        let names: Vec<&str> = Self::ALL.iter().map(|f| f.spec().name).collect();
        names.join(", ")
    }
}

/// What a godan verb does by its last kana: the sound it takes before ます (い row), before ない
/// (あ row), and its て and た endings.
const GODAN: [(char, char, char, &str, &str); 9] = [
    ('う', 'い', 'わ', "って", "った"),
    ('く', 'き', 'か', "いて", "いた"),
    ('ぐ', 'ぎ', 'が', "いで", "いだ"),
    ('す', 'し', 'さ', "して", "した"),
    ('つ', 'ち', 'た', "って", "った"),
    ('ぬ', 'に', 'な', "んで", "んだ"),
    ('ぶ', 'び', 'ば', "んで", "んだ"),
    ('む', 'み', 'ま', "んで", "んだ"),
    ('る', 'り', 'ら', "って", "った"),
];

/// `word` in `form`, by the rules of `group`; `None` when the word does not end the way the group
/// says (the model named the wrong group). Works on text and on its reading alike.
pub fn conjugate(group: Group, form: Form, word: &str) -> Option<String> {
    match group {
        Group::Ichidan => ichidan(form, word),
        Group::Godan => godan(form, word),
        Group::Irregular => irregular(form, word),
        Group::IAdjective => i_adjective(form, word),
        Group::NaAdjective => Some(na_adjective(form, word)),
    }
}

/// The kana of the い and え rows: the only sounds an ichidan verb has before る.
const I_E_ROWS: &str = "いきぎしじちぢにひびぴみりえけげせぜてでねへべぺめれ";

/// Verbs in る that are godan, written in kanji, though they sound ichidan (帰る かえる).
const GODAN_LOOKALIKES: [&str; 14] = [
    "帰る", "入る", "走る", "切る", "知る", "要る", "減る", "蹴る", "参る", "散る", "滑る", "喋る",
    "握る", "焦る",
];

/// Verbs in る that are ichidan, written in kanji, that only a guess would take for godan.
const ICHIDAN_LOOKALIKES: [&str; 8] = [
    "見る", "着る", "寝る", "煮る", "居る", "得る", "出る", "経る",
];

/// Readings of both an ichidan and a godan verb in る (変える and 帰る are かえる): written in kana
/// alone, the group cannot be told.
const HOMOPHONES: [&str; 10] = [
    "かえる",
    "いる",
    "きる",
    "はいる",
    "はしる",
    "しる",
    "へる",
    "ける",
    "ねる",
    "てる",
];

/// Whether `text` (read `kana`) can be of `group`: the ending the group needs, and the verbs that
/// are known to be of the other group. `Err` says why not, for the model. The rules cannot tell a
/// wrong group from a right one by the reading alone, so what they cannot know is refused.
pub fn check(group: Group, text: &str, kana: &str) -> Result<(), String> {
    let (ichidan, godan) = (group == Group::Ichidan, group == Group::Godan);
    if !(ichidan || godan) || !kana.ends_with('る') {
        return Ok(());
    }
    let before = kana.chars().rev().nth(1).unwrap_or('る');
    if ichidan && !I_E_ROWS.contains(before) {
        return Err(format!(
            "「{text}」 cannot be ichidan: the sound before る is not い or え, so it is godan"
        ));
    }
    let said = |list: &[&str]| list.iter().any(|w| text.ends_with(w));
    if ichidan && said(&GODAN_LOOKALIKES) {
        return Err(format!("「{text}」 is godan, not ichidan"));
    }
    if godan && said(&ICHIDAN_LOOKALIKES) {
        return Err(format!("「{text}」 is ichidan, not godan"));
    }
    if text == kana && HOMOPHONES.contains(&kana) {
        return Err(format!(
            "「{text}」 could be a godan verb or an ichidan one: send it in kanji so I know which"
        ));
    }
    Ok(())
}

/// 食べる: the る goes, the ending is added to the stem.
fn ichidan(form: Form, word: &str) -> Option<String> {
    let stem = word.strip_suffix('る')?;
    Some(format!("{stem}{}", form.spec().ending))
}

/// The honorific verbs that take い, not り, before ます (くださいます).
const HONORIFICS: [&str; 8] = [
    "くださる",
    "下さる",
    "いらっしゃる",
    "おっしゃる",
    "仰る",
    "なさる",
    "為さる",
    "ござる",
];

/// 書く: the last kana changes by the table. Some words do not follow it: 行く takes って and
/// った, ある has no ある-negative (ない), and the honorific verbs take い before ます.
fn godan(form: Form, word: &str) -> Option<String> {
    let last = word.chars().next_back()?;
    let stem = &word[..word.len() - last.len_utf8()];
    let (_, i, a, te, ta) = GODAN.iter().find(|row| row.0 == last)?;
    if form == Form::Nai && matches!(word, "ある" | "有る") {
        return Some("ない".to_owned());
    }
    if form == Form::Masu && HONORIFICS.iter().any(|h| word.ends_with(h)) {
        return Some(format!("{stem}います"));
    }
    let goes = word.ends_with("行く") || word.ends_with("いく");
    let (te, ta) = if goes {
        ("って", "った")
    } else {
        (*te, *ta)
    };
    Some(match form {
        Form::Masu => format!("{stem}{i}ます"),
        Form::Te => format!("{stem}{te}"),
        Form::Nai => format!("{stem}{a}ない"),
        Form::Ta => format!("{stem}{ta}"),
    })
}

/// する (しない, した), 来る and くる (こない, but きます, きて, きた), and the verbs made with them.
fn irregular(form: Form, word: &str) -> Option<String> {
    let suffix = form.spec().ending;
    if let Some(stem) = word.strip_suffix("する") {
        return Some(format!("{stem}し{suffix}"));
    }
    if let Some(stem) = word.strip_suffix("来る") {
        return Some(format!("{stem}来{suffix}"));
    }
    let stem = word.strip_suffix("くる")?;
    let sound = if form == Form::Nai { 'こ' } else { 'き' };
    Some(format!("{stem}{sound}{suffix}"))
}

/// 大きい: い becomes くて, くない, かった; the polite form just adds です. いい is よい here
/// (よくて), though かわいい is not.
fn i_adjective(form: Form, word: &str) -> Option<String> {
    let stem = word.strip_suffix('い')?;
    if form == Form::Masu {
        return Some(format!("{word}です"));
    }
    // いい and what it ends (かっこいい, 気持ちいい, 頭がいい) take よ; かわいい is a plain い.
    let stem = match word.strip_suffix("いい") {
        Some(front) if !word.ends_with("かわいい") => format!("{front}よ"),
        _ => stem.to_owned(),
    };
    let ending = match form {
        Form::Te => "くて",
        Form::Nai => "くない",
        _ => "かった",
    };
    Some(format!("{stem}{ending}"))
}

/// きれい: です, で, ではない, だった after the word.
fn na_adjective(form: Form, word: &str) -> String {
    format!("{word}{}", form.spec().na_ending)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// All four forms of `word`, in teaching order.
    fn forms(group: Group, word: &str) -> Vec<String> {
        Form::ALL
            .iter()
            .map(|&form| conjugate(group, form, word).unwrap())
            .collect()
    }

    #[test]
    fn ichidan_verbs_drop_the_ru() {
        assert_eq!(
            forms(Group::Ichidan, "食べる"),
            ["食べます", "食べて", "食べない", "食べた"]
        );
        assert_eq!(
            forms(Group::Ichidan, "みる"),
            ["みます", "みて", "みない", "みた"]
        );
    }

    #[test]
    fn every_godan_ending_changes_row_as_the_table_says() {
        // (dictionary form, ます, て, ない, た): one verb for each of the nine endings.
        let verbs = [
            ("買う", "買います", "買って", "買わない", "買った"),
            ("書く", "書きます", "書いて", "書かない", "書いた"),
            ("泳ぐ", "泳ぎます", "泳いで", "泳がない", "泳いだ"),
            ("話す", "話します", "話して", "話さない", "話した"),
            ("待つ", "待ちます", "待って", "待たない", "待った"),
            ("死ぬ", "死にます", "死んで", "死なない", "死んだ"),
            ("遊ぶ", "遊びます", "遊んで", "遊ばない", "遊んだ"),
            ("読む", "読みます", "読んで", "読まない", "読んだ"),
            ("帰る", "帰ります", "帰って", "帰らない", "帰った"),
        ];
        assert_eq!(verbs.len(), GODAN.len());
        for (word, masu, te, nai, ta) in verbs {
            assert_eq!(forms(Group::Godan, word), [masu, te, nai, ta], "{word}");
        }
    }

    #[test]
    fn the_readings_are_conjugated_the_same_way_as_the_text() {
        assert_eq!(
            forms(Group::Godan, "かえる"),
            ["かえります", "かえって", "かえらない", "かえった"]
        );
        assert_eq!(
            forms(Group::Ichidan, "たべる"),
            ["たべます", "たべて", "たべない", "たべた"]
        );
    }

    #[test]
    fn iku_takes_the_tte_ending_and_aru_has_the_negative_nai() {
        assert_eq!(
            forms(Group::Godan, "行く"),
            ["行きます", "行って", "行かない", "行った"]
        );
        assert_eq!(
            forms(Group::Godan, "いく"),
            ["いきます", "いって", "いかない", "いった"]
        );
        // The same for a verb made with it, in text or in kana.
        assert_eq!(
            conjugate(Group::Godan, Form::Te, "持って行く").unwrap(),
            "持って行って"
        );
        assert_eq!(
            conjugate(Group::Godan, Form::Ta, "もっていく").unwrap(),
            "もっていった"
        );
        // A verb that only ends alike keeps the rule.
        assert_eq!(conjugate(Group::Godan, Form::Te, "書く").unwrap(), "書いて");
        // ある: ない for the negative, the rule for the rest.
        assert_eq!(
            forms(Group::Godan, "ある"),
            ["あります", "あって", "ない", "あった"]
        );
        assert_eq!(
            forms(Group::Godan, "有る"),
            ["有ります", "有って", "ない", "有った"]
        );
    }

    #[test]
    fn suru_and_kuru_are_irregular_in_text_and_in_kana() {
        assert_eq!(
            forms(Group::Irregular, "する"),
            ["します", "して", "しない", "した"]
        );
        assert_eq!(
            forms(Group::Irregular, "勉強する"),
            ["勉強します", "勉強して", "勉強しない", "勉強した"]
        );
        assert_eq!(
            forms(Group::Irregular, "来る"),
            ["来ます", "来て", "来ない", "来た"]
        );
        // The kana of 来る: こない, but きます, きて and きた.
        assert_eq!(
            forms(Group::Irregular, "くる"),
            ["きます", "きて", "こない", "きた"]
        );
        assert_eq!(
            forms(Group::Irregular, "もってくる"),
            ["もってきます", "もってきて", "もってこない", "もってきた"]
        );
    }

    #[test]
    fn adjectives_take_their_own_endings() {
        assert_eq!(
            forms(Group::IAdjective, "大きい"),
            ["大きいです", "大きくて", "大きくない", "大きかった"]
        );
        // いい is よい in every form but the polite one; かわいい is a plain い.
        assert_eq!(
            forms(Group::IAdjective, "いい"),
            ["いいです", "よくて", "よくない", "よかった"]
        );
        assert_eq!(
            forms(Group::IAdjective, "かっこいい"),
            [
                "かっこいいです",
                "かっこよくて",
                "かっこよくない",
                "かっこよかった"
            ]
        );
        assert_eq!(
            forms(Group::IAdjective, "かわいい"),
            ["かわいいです", "かわいくて", "かわいくない", "かわいかった"]
        );
        // What ends in いい takes よ, whatever comes before it.
        for word in ["気持ちいい", "頭がいい", "格好いい"] {
            let te = conjugate(Group::IAdjective, Form::Te, word).unwrap();
            assert_eq!(te, format!("{}よくて", word.strip_suffix("いい").unwrap()));
        }
        assert_eq!(
            conjugate(Group::IAdjective, Form::Ta, "良い").unwrap(),
            "良かった"
        );
        assert_eq!(
            forms(Group::NaAdjective, "きれい"),
            ["きれいです", "きれいで", "きれいではない", "きれいだった"]
        );
    }

    #[test]
    fn the_honorific_verbs_take_i_before_masu_and_the_rest_as_usual() {
        for (word, masu, te) in [
            ("くださる", "くださいます", "くださって"),
            ("下さる", "下さいます", "下さって"),
            ("いらっしゃる", "いらっしゃいます", "いらっしゃって"),
            ("おっしゃる", "おっしゃいます", "おっしゃって"),
            ("なさる", "なさいます", "なさって"),
            ("ござる", "ございます", "ござって"),
        ] {
            assert_eq!(conjugate(Group::Godan, Form::Masu, word).unwrap(), masu);
            assert_eq!(conjugate(Group::Godan, Form::Te, word).unwrap(), te);
        }
        assert_eq!(
            conjugate(Group::Godan, Form::Nai, "くださる").unwrap(),
            "くださらない"
        );
    }

    #[test]
    fn a_group_that_cannot_be_right_for_the_word_is_refused_and_a_guess_is_not_taken() {
        let refused = |group, text, kana| check(group, text, kana).unwrap_err();
        // Not ichidan: no い or え sound before る.
        assert!(refused(Group::Ichidan, "取る", "とる").contains("cannot be ichidan"));
        assert!(refused(Group::Ichidan, "あがる", "あがる").contains("cannot be ichidan"));
        // Known look-alikes, by their kanji, in either direction.
        assert_eq!(
            refused(Group::Ichidan, "帰る", "かえる"),
            "「帰る」 is godan, not ichidan"
        );
        assert_eq!(
            refused(Group::Ichidan, "走る", "はしる"),
            "「走る」 is godan, not ichidan"
        );
        assert_eq!(
            refused(Group::Godan, "見る", "みる"),
            "「見る」 is ichidan, not godan"
        );
        // The same sound in kana alone could be either: ask for the kanji.
        for group in [Group::Ichidan, Group::Godan] {
            assert!(refused(group, "かえる", "かえる").contains("send it in kanji"));
            assert!(refused(group, "はしる", "はしる").contains("send it in kanji"));
        }
        // What is sure is let through, in kanji or in kana.
        for (group, text, kana) in [
            (Group::Ichidan, "食べる", "たべる"),
            (Group::Ichidan, "変える", "かえる"),
            (Group::Ichidan, "たべる", "たべる"),
            (Group::Ichidan, "おきる", "おきる"),
            (Group::Godan, "取る", "とる"),
            (Group::Godan, "書く", "かく"),
            (Group::Irregular, "する", "する"),
            (Group::IAdjective, "大きい", "おおきい"),
        ] {
            assert_eq!(check(group, text, kana), Ok(()), "{text}");
        }
    }

    #[test]
    fn a_word_that_does_not_end_as_its_group_says_has_no_forms() {
        for (group, word) in [
            (Group::Ichidan, "書く"),
            (Group::Godan, "食べ"),
            (Group::Godan, "ふ"),
            (Group::Irregular, "書く"),
            (Group::IAdjective, "きれ"),
            (Group::Godan, ""),
        ] {
            for form in Form::ALL {
                assert_eq!(conjugate(group, form, word), None, "{word}");
            }
        }
    }

    #[test]
    fn groups_and_forms_are_named_the_way_the_model_writes_them() {
        assert_eq!(Group::parse(" Godan "), Some(Group::Godan));
        assert_eq!(Group::parse("i-adj"), Some(Group::IAdjective));
        assert_eq!(Group::parse("verb"), None);
        assert_eq!(Form::parse("TE"), Some(Form::Te));
        assert_eq!(Form::parse("potential"), None);
        assert_eq!(Form::Nai.spec().label, "negative");
        assert_eq!(Form::names(), "masu, te, nai, ta");
        assert_eq!(Group::names(), "godan, ichidan, irregular, i-adj, na-adj");
    }
}
