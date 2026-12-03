//! Short picture hints for remembering the shape of each hiragana and katakana (our own wording).

use crate::romaji;

const BASIC: [(&str, &str); 46] = [
    (
        "あ",
        "a cross over a big loop, like an apple tied with string",
    ),
    ("い", "two eels side by side: \"ee\""),
    ("う", "a mouth saying \"oo\", with a dash above"),
    ("え", "a dash on a zigzag, someone asking \"eh?\""),
    ("お", "like あ with a dot at the side: \"oh!\""),
    ("か", "a karate kick, with a little dash"),
    ("き", "a key with two teeth"),
    ("く", "a bird's beak going \"coo\""),
    ("け", "a keg lying on its side"),
    ("こ", "two coins lying flat"),
    ("さ", "like き with one line fewer"),
    ("し", "a fishhook: she goes fishing"),
    ("す", "a swing with a loop in its rope"),
    ("せ", "a line with two legs, saying \"seh\""),
    ("そ", "a zigzag sewing stitch"),
    ("た", "looks like the letters t and a"),
    ("ち", "a backwards 5, cheeky"),
    ("つ", "one big tsunami wave"),
    ("て", "a tail hanging from a table"),
    ("と", "a toe with a thorn in it"),
    ("な", "a cross with a knot below"),
    ("に", "a needle beside two threads"),
    ("ぬ", "noodles with chopsticks"),
    ("ね", "like ぬ, with a cat's tail: neko is cat"),
    ("の", "one curl: the round \"no\" sign"),
    ("は", "a line beside a cross with a loop: \"ha!\""),
    ("ひ", "a big grin: \"hee hee\""),
    ("ふ", "Mount Fuji with puffs of smoke"),
    ("へ", "a gentle hill, a roof"),
    ("ほ", "like は with one more line on top"),
    ("ま", "two lines crossed with a loop: mama"),
    ("み", "looks like the number 21"),
    ("む", "a cow's \"moo\", with a tail and a dot"),
    ("め", "an eye: me means eye"),
    ("も", "a fishhook with two lines across"),
    ("や", "a yak with a horn"),
    ("ゆ", "a fish swimming in a U"),
    ("よ", "a yo-yo hanging on its string"),
    ("ら", "a rabbit with one ear"),
    ("り", "two river banks"),
    ("る", "a road that ends in a loop"),
    ("れ", "like ね and わ, with a leg kicking out"),
    ("ろ", "like る without the loop"),
    ("わ", "like ね, but the tail opens wide"),
    ("を", "someone kicking: only used after a word"),
    ("ん", "a small n with a tail"),
];

const KATAKANA: [(&str, &str); 46] = [
    ("ア", "a flag on a pole: \"ah!\""),
    ("イ", "a leaning stick with a short slash: \"ee\""),
    ("ウ", "a hat with a dot on top, over a roof: \"oo\""),
    ("エ", "a steel beam, like a capital I: \"eh\""),
    ("オ", "a cross with a curved leg: \"oh\""),
    ("カ", "a bent arm with a quick flick: karate"),
    ("キ", "a key with two bars"),
    ("ク", "a bird's beak: one slash and a hook"),
    ("ケ", "like ク with a short bar beside it: a keg tag"),
    ("コ", "a square corner, like a flat C"),
    ("サ", "a sailboat mast with a crossbar"),
    (
        "シ",
        "three strokes lying on their side, the last one rising: \"she\" smiles",
    ),
    ("ス", "a slide with a little tail: \"soo\""),
    ("セ", "a chair seen from the side: \"seh\""),
    (
        "ソ",
        "two strokes standing up, the long one falling: a sewing needle",
    ),
    ("タ", "ク with a line through it: \"ta\""),
    ("チ", "a flag on a bent pole: \"chee\""),
    (
        "ツ",
        "three strokes standing up and falling, like rain: \"tsu\"",
    ),
    ("テ", "a telephone pole with two arms"),
    ("ト", "a totem pole with one short branch"),
    ("ナ", "a cross with a drooping arm"),
    ("ニ", "two bars: ni means two"),
    ("ヌ", "like ス with an extra chopstick: noodles"),
    ("ネ", "a tree with a roof: a nest"),
    ("ノ", "one slash falling: a notch"),
    ("ハ", "two legs apart, like a roof: \"ha!\""),
    ("ヒ", "a high heel: \"hee\""),
    ("フ", "one hook only: a ski jump, \"foo\""),
    ("ヘ", "a gentle hill, the same as へ"),
    ("ホ", "a pine tree with two drops: \"ho\""),
    ("マ", "a mallet head with a tail: \"ma\""),
    ("ミ", "three slanted lines: mi means three"),
    ("ム", "a small cow horn: \"moo\""),
    ("メ", "an X mark: \"meh\""),
    ("モ", "a moth with two wings on a stem"),
    ("ヤ", "a yak horn on a bar"),
    ("ユ", "a square U with a base: \"you\""),
    ("ヨ", "an E turned on its back: a yo-yo"),
    ("ラ", "a rabbit's ear: two bars and a hook"),
    ("リ", "two straight reeds, the right one longer"),
    ("ル", "two legs walking: a kangaroo"),
    ("レ", "the letter L: a lever"),
    ("ロ", "a square mouth: \"roh\""),
    ("ワ", "a hook with a short bar on its left: \"wa\""),
    ("ヲ", "like ヨ with a kick: only used after a word"),
    (
        "ン",
        "two strokes lying on their side, the long one rising: \"n\"",
    ),
];

/// The long-vowel mark items: the dash holds the vowel of the kana before it.
const LONG: [&str; 3] = ["カー", "ミー", "ルー"];

const VOICED: &str = "がぎぐげござじずぜぞだぢづでどばびぶべぼ";
const BASE_OF_VOICED: &str = "かきくけこさしすせそたちつてとはひふへほ";
const HALF: &str = "ぱぴぷぺぽ";
const BASE_OF_HALF: &str = "はひふへほ";

/// The hint for one hiragana or katakana, if there is one.
pub fn shape(kana: &str) -> Option<String> {
    if let Some((_, hint)) = BASIC.iter().chain(&KATAKANA).find(|(k, _)| *k == kana) {
        return Some((*hint).to_owned());
    }
    if LONG.contains(&kana) {
        return Some("the dash holds the vowel twice as long".to_owned());
    }
    let mut chars = kana.chars();
    let c = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    // A marked kana points at the plain one, in its own script.
    let katakana = romaji::is_katakana(c);
    let hira = romaji::to_hiragana(c);
    let own = |base: char| {
        if katakana {
            romaji::to_katakana(base)
        } else {
            base
        }
    };
    if let Some(i) = VOICED.chars().position(|x| x == hira) {
        let base = own(BASE_OF_VOICED.chars().nth(i)?);
        return Some(format!("{base} with two dots: the sound turns voiced"));
    }
    if let Some(i) = HALF.chars().position(|x| x == hira) {
        let base = own(BASE_OF_HALF.chars().nth(i)?);
        return Some(format!("{base} with a small circle: a p sound"));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_basic_kana_has_a_hint() {
        assert!(shape("め").unwrap().contains("eye"));
        assert_eq!(
            shape("が").as_deref(),
            Some("か with two dots: the sound turns voiced")
        );
        assert_eq!(
            shape("ぴ").as_deref(),
            Some("ひ with a small circle: a p sound")
        );
        assert_eq!(shape("きょ"), None);
        assert_eq!(
            shape("ガ").as_deref(),
            Some("カ with two dots: the sound turns voiced")
        );
        assert_eq!(
            shape("ピ").as_deref(),
            Some("ヒ with a small circle: a p sound")
        );
        assert!(shape("シ").unwrap().contains("lying on their side"));
        assert!(shape("ツ").unwrap().contains("standing up"));
        assert!(shape("ミー").unwrap().contains("twice as long"));
        assert_eq!(shape("キョ"), None);
        let table = crate::kana::table();
        let missing: Vec<&str> = table
            .kana()
            .map(|k| k.char.as_str())
            .filter(|k| k.chars().count() == 1 && shape(k).is_none())
            .collect();
        assert!(missing.is_empty(), "{missing:?}");
    }
}
