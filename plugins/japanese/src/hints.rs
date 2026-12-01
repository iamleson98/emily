//! Short picture hints for remembering the shape of each hiragana (our own wording).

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

const VOICED: &str = "がぎぐげござじずぜぞだぢづでどばびぶべぼ";
const BASE_OF_VOICED: &str = "かきくけこさしすせそたちつてとはひふへほ";
const HALF: &str = "ぱぴぷぺぽ";
const BASE_OF_HALF: &str = "はひふへほ";

/// The hint for one hiragana, if there is one.
pub fn shape(kana: &str) -> Option<String> {
    if let Some((_, hint)) = BASIC.iter().find(|(k, _)| *k == kana) {
        return Some((*hint).to_owned());
    }
    let mut chars = kana.chars();
    let c = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    if let Some(i) = VOICED.chars().position(|x| x == c) {
        let base = BASE_OF_VOICED.chars().nth(i)?;
        return Some(format!("{base} with two dots: the sound turns voiced"));
    }
    if let Some(i) = HALF.chars().position(|x| x == c) {
        let base = BASE_OF_HALF.chars().nth(i)?;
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
        let pack = crate::content::pack();
        let missing: Vec<&str> = pack
            .hiragana()
            .map(|k| k.char.as_str())
            .filter(|k| k.chars().count() == 1 && shape(k).is_none())
            .collect();
        assert!(missing.is_empty(), "{missing:?}");
    }
}
