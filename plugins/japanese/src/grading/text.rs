//! Grading an English answer from the transcript: does it contain one of the accepted answers?
//!
//! Pure functions. The answer and the accepted answers are lowercased, stripped of punctuation
//! and of "a", "an", "the" and "to", and lightly stemmed ("eating" and "eats" are "eat"). An
//! answer is right when an accepted answer is a run of words in what was heard.

/// How an English answer went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Judged {
    /// An accepted answer was said.
    Right,
    /// Almost: one or two letters off an accepted answer (likely a mishearing).
    Near,
    /// Something else; this is what was heard.
    Wrong(String),
    /// Nothing usable: no words, or the recogniser was not sure what it heard.
    Unclear,
}

/// Below this transcript confidence a wrong answer is not trusted: it is asked for again.
const MIN_CONFIDENCE: f32 = 0.5;

/// Grade `heard` against the `accepted` answers. `confidence` is the recogniser's, if known.
pub fn judge(accepted: &[String], heard: &str, confidence: Option<f32>) -> Judged {
    let said = words(heard);
    if said.is_empty() {
        return Judged::Unclear;
    }
    let targets: Vec<Vec<String>> = accepted
        .iter()
        .map(|a| words(a))
        .filter(|w| !w.is_empty())
        .collect();
    if targets.iter().any(|target| contains_run(&said, target)) {
        return Judged::Right;
    }
    if targets.iter().any(|target| near_run(&said, target)) {
        return Judged::Near;
    }
    if confidence.is_some_and(|c| c < MIN_CONFIDENCE) {
        return Judged::Unclear;
    }
    Judged::Wrong(heard.trim().trim_end_matches(['.', '!', '?']).to_owned())
}

/// The first letter of the first accepted answer, for the cue after a miss.
pub fn first_letter(accepted: &[String]) -> Option<char> {
    accepted
        .iter()
        .find_map(|a| words(a).first()?.chars().next())
        .map(|c| c.to_ascii_uppercase())
}

/// Words that sound alike, each group written as its first word: the recogniser may write any
/// of them for what was said.
const HOMOPHONES: &[&[&str]] = &[
    &["two", "too", "to", "2"],
    &["four", "for", "4"],
    &["eight", "ate", "8"],
    &["one", "won", "1"],
    &["eye", "i", "aye"],
    &["no", "know"],
    &["buy", "by", "bye"],
    &["right", "write"],
    &["see", "sea"],
    &["sun", "son"],
    &["hear", "here"],
    &["there", "their"],
    &["red", "read"],
    &["meet", "meat"],
    &["week", "weak"],
    &["hour", "our"],
    &["night", "knight"],
    &["wait", "weight"],
];

/// Words around an answer that are not part of it ("I think it's ...", "maybe").
const CARRIERS: &[&str] = &[
    "eye", "think", "it", "its", "is", "means", "mean", "maybe", "probably", "um", "uh", "so",
    "that", "this", "the", "answer", "say", "says", "guess",
];

/// The longest answer (in letters, stemmed) that must be said on its own, not found inside a
/// sentence.
const SHORT_ANSWER: usize = 2;

/// The words of `text`, normalised: lowercase, no punctuation, homophones as one word, no
/// "a", "an", "the" or an infinitive "to", and lightly stemmed.
fn words(text: &str) -> Vec<String> {
    let lowered = text.to_lowercase();
    let raw: Vec<String> = lowered
        .split(|c: char| !c.is_alphanumeric() && c != '\'')
        .filter(|w| !w.is_empty())
        .map(|w| w.replace('\'', ""))
        .collect();
    // "to eat" is "eat", but "to" alone (or "two") is the number.
    let last = raw.len().saturating_sub(1);
    raw.iter()
        .enumerate()
        .filter(|(i, w)| !(*w == "to" && i < &last))
        .map(|(_, w)| homophone(w))
        .filter(|w| !matches!(w.as_str(), "a" | "an" | "the"))
        .map(|w| stem(&w))
        .collect()
}

/// The first word of the homophone group `word` belongs to.
fn homophone(word: &str) -> String {
    HOMOPHONES
        .iter()
        .find(|group| group.contains(&word))
        .map_or(word, |group| group[0])
        .to_owned()
}

/// A light stem: plural, `-ing`, `-ed`, a final `e`, `y` for `i`. Only meant to make two
/// spellings of one word equal ("apples" and "apple", "making" and "make", "movies" and "movie").
fn stem(word: &str) -> String {
    let cut = |suffix: &str, min: usize| {
        word.strip_suffix(suffix)
            .filter(|rest| rest.chars().count() >= min)
            .map(str::to_owned)
    };
    let stemmed = cut("ies", 2)
        .map(|rest| format!("{rest}y"))
        .or_else(|| cut("ing", 3))
        .or_else(|| cut("ed", 3))
        .or_else(|| cut("es", 3))
        .or_else(|| {
            word.strip_suffix('s')
                .filter(|r| r.len() >= 3 && !r.ends_with(['s', 'u', 'i']))
                .map(str::to_owned)
        })
        .unwrap_or_else(|| word.to_owned());
    let stemmed = undouble(stemmed);
    let stemmed = stemmed
        .strip_suffix('e')
        .filter(|r| r.len() >= 2)
        .map_or(stemmed.clone(), str::to_owned);
    stemmed
        .strip_suffix('y')
        .filter(|r| r.len() >= 2)
        .map_or(stemmed.clone(), |r| format!("{r}i"))
}

/// `runn` is `run`: a doubled last letter left by dropping `-ing` or `-ed`.
fn undouble(word: String) -> String {
    let mut chars = word.chars().rev();
    match (chars.next(), chars.next()) {
        (Some(a), Some(b)) if a == b && a.is_alphabetic() && !"aeiouls".contains(a) => {
            word[..word.len() - a.len_utf8()].to_owned()
        }
        _ => word,
    }
}

/// Whether `target` is said: a run of consecutive words in `said`; a very short answer ("no",
/// "I") only when nothing but carrier words come with it.
fn contains_run(said: &[String], target: &[String]) -> bool {
    let found = said.windows(target.len()).any(|w| w == target);
    let short = target.len() == 1 && target[0].chars().count() <= SHORT_ANSWER;
    found
        && (!short
            || said
                .iter()
                .all(|w| *w == target[0] || CARRIERS.iter().any(|c| stem(c) == *w)))
}

/// Whether some run of `said` as long as `target` is one or two letters off it (one for short
/// answers).
fn near_run(said: &[String], target: &[String]) -> bool {
    let want = target.join(" ");
    let allowed = if want.chars().count() <= 4 { 1 } else { 2 };
    said.windows(target.len()).any(|w| {
        let heard = w.join(" ");
        heard != want && edit_distance(&heard, &want) <= allowed
    })
}

/// The number of single-letter changes between two strings.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (diagonal + usize::from(ca != *cb))
                .min(row[j] + 1)
                .min(above + 1);
            diagonal = above;
        }
    }
    row[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accepted(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn an_accepted_answer_in_the_transcript_is_right() {
        let eat = accepted(&["eat", "to eat"]);
        assert_eq!(judge(&eat, "eat", Some(0.9)), Judged::Right);
        assert_eq!(judge(&eat, "To eat.", Some(0.9)), Judged::Right);
        assert_eq!(judge(&eat, "I think it's to eat", Some(0.9)), Judged::Right);
        assert_eq!(judge(&eat, "he eats", Some(0.9)), Judged::Right);
        assert_eq!(judge(&eat, "eating", None), Judged::Right);
    }

    #[test]
    fn a_synonym_the_model_listed_is_right() {
        let hello = accepted(&["hello", "good afternoon"]);
        assert_eq!(judge(&hello, "good afternoon", Some(0.8)), Judged::Right);
        assert_eq!(judge(&hello, "Hello!", Some(0.8)), Judged::Right);
    }

    #[test]
    fn a_word_that_only_looks_like_the_answer_is_not_right() {
        let eat = accepted(&["eat"]);
        assert_eq!(judge(&eat, "heat", Some(0.9)), Judged::Near);
        assert_eq!(
            judge(&accepted(&["rain"]), "train", Some(0.9)),
            Judged::Near
        );
        assert_eq!(
            judge(&eat, "drink", Some(0.9)),
            Judged::Wrong("drink".to_owned())
        );
    }

    #[test]
    fn nothing_heard_or_a_doubtful_wrong_answer_is_unclear() {
        let eat = accepted(&["eat"]);
        assert_eq!(judge(&eat, "", Some(0.9)), Judged::Unclear);
        assert_eq!(judge(&eat, "  . ", None), Judged::Unclear);
        assert_eq!(judge(&eat, "drink", Some(0.2)), Judged::Unclear);
        // A right answer is right even when the recogniser was unsure.
        assert_eq!(judge(&eat, "eat", Some(0.2)), Judged::Right);
    }

    #[test]
    fn a_two_word_answer_needs_both_words_in_a_row() {
        let rain = accepted(&["rain gear"]);
        assert_eq!(judge(&rain, "rain gear", Some(0.9)), Judged::Right);
        assert_eq!(
            judge(&rain, "gear rain", Some(0.9)),
            Judged::Wrong("gear rain".to_owned())
        );
    }

    #[test]
    fn the_cue_is_the_first_letter_of_the_first_answer() {
        assert_eq!(first_letter(&accepted(&["to eat", "eat"])), Some('E'));
        assert_eq!(first_letter(&accepted(&[])), None);
    }

    #[test]
    fn plurals_endings_and_final_e_do_not_matter() {
        for (said, answer) in [
            ("apples", "apple"),
            ("I eat vegetables", "vegetable"),
            ("movie", "movies"),
            ("making", "make"),
            ("it's a house", "houses"),
            ("studies", "study"),
        ] {
            assert_eq!(
                judge(&accepted(&[answer]), said, Some(0.9)),
                Judged::Right,
                "{said}"
            );
        }
    }

    #[test]
    fn words_that_sound_alike_are_the_same_word() {
        for (said, answer) in [
            ("to", "two"),
            ("too", "two"),
            ("for", "four"),
            ("ate", "eight"),
            ("I", "eye"),
            ("know", "no"),
            ("write", "right"),
            ("meat", "meet"),
        ] {
            assert_eq!(
                judge(&accepted(&[answer]), said, Some(0.9)),
                Judged::Right,
                "{said}"
            );
        }
        // The infinitive "to" is still dropped.
        assert_eq!(
            judge(&accepted(&["eat"]), "to eat", Some(0.9)),
            Judged::Right
        );
    }

    #[test]
    fn a_very_short_answer_is_not_found_inside_a_sentence() {
        let eye = accepted(&["eye", "I"]);
        assert_eq!(judge(&eye, "I", Some(0.9)), Judged::Right);
        assert_eq!(judge(&eye, "it's eye", Some(0.9)), Judged::Right);
        assert!(matches!(
            judge(&eye, "I think it's rain", Some(0.9)),
            Judged::Wrong(_)
        ));
        let no = accepted(&["no"]);
        assert_eq!(judge(&no, "I think no", Some(0.9)), Judged::Right);
        assert!(matches!(
            judge(&no, "no rain today", Some(0.9)),
            Judged::Wrong(_)
        ));
    }

    #[test]
    fn stems_are_light() {
        for (word, stem_of) in [
            ("eats", "eat"),
            ("eating", "eat"),
            ("running", "run"),
            ("walked", "walk"),
            ("bus", "bus"),
            ("glass", "glass"),
        ] {
            assert_eq!(stem(word), stem_of, "{word}");
        }
    }
}
