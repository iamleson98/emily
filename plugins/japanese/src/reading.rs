//! What a card shows for a Japanese text: its reading in hiragana, romaji and pitch accent.
//!
//! With VOICEVOX installed, the reading and the accent come from its Open JTalk dictionary
//! ([`VoicevoxAnalyzer`]). Without it (not installed, or it fails to load) the tutor falls back
//! to the content pack's reading, or to the text itself, and shows no pitch. Reading never
//! fails: a missing voice must not stop a lesson.

use std::path::PathBuf;

use emily_tts::voicevox::{self, VoiceStyle};

use crate::content::Pack;
use crate::romaji;

/// One accent phrase as the analyzer reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct Phrase {
    /// The moras in katakana (`ア`, `メ`, `キョ`, `ッ`, `ー`).
    pub moras: Vec<String>,
    /// The 1-based mora of the downstep. VOICEVOX writes a flat phrase as `accent == moras.len()`.
    pub accent: usize,
}

/// The analyzer's answer for a text.
#[derive(Debug, Clone, PartialEq)]
pub struct Analysis {
    /// The accent phrases, in order.
    pub phrases: Vec<Phrase>,
    /// The credit the voice's terms ask for (`VOICEVOX:No.7`).
    pub credit: Option<String>,
}

/// Turns text into accent phrases. A trait so tests do not need VOICEVOX.
pub trait Analyzer: Send + Sync {
    /// Analyze `text` (blocking; may load a model). The error is only logged.
    fn analyze(&self, text: &str) -> Result<Analysis, String>;
}

/// The analyzer that uses the shared VOICEVOX engine of `emily-tts`.
pub struct VoicevoxAnalyzer {
    models_dir: PathBuf,
    style: VoiceStyle,
}

impl VoicevoxAnalyzer {
    /// An analyzer for the VOICEVOX install under `models_dir` speaking in `style`.
    pub fn new(models_dir: PathBuf, style: VoiceStyle) -> Self {
        Self { models_dir, style }
    }
}

impl Analyzer for VoicevoxAnalyzer {
    fn analyze(&self, text: &str) -> Result<Analysis, String> {
        // Cheap check first, so a machine without VOICEVOX never tries to load it.
        voicevox::check_installed(&voicevox::install::dir(&self.models_dir))
            .map_err(|e| e.to_string())?;
        let engine = voicevox::shared(&self.models_dir, &self.style)
            .get()
            .map_err(|e| e.to_string())?;
        let phrases = engine.analyze(text).map_err(|e| e.to_string())?;
        Ok(Analysis {
            phrases: phrases
                .into_iter()
                .map(|p| Phrase {
                    accent: p.accent,
                    moras: p.moras.into_iter().map(|m| m.text).collect(),
                })
                .collect(),
            credit: Some(engine.credit()),
        })
    }
}

/// One mora of the displayed reading.
#[derive(Debug, Clone, PartialEq)]
pub struct Mora {
    /// In hiragana (a long mark stays `ー`).
    pub kana: String,
    /// Spoken with a high pitch.
    pub high: bool,
    /// Its romaji (a small `っ` shows the consonant it doubles).
    pub romaji: String,
}

/// The reading of a text, ready for a card.
#[derive(Debug, Clone, PartialEq)]
pub struct Reading {
    /// The whole reading in hiragana.
    pub kana: String,
    /// The reading in romaji (`None` when the text has kanji and no reading is known).
    pub romaji: Option<String>,
    /// Per accent phrase, its moras with their pitch. Empty when the pitch is unknown.
    pub phrases: Vec<Vec<Mora>>,
    /// The voice credit, when the voice was used.
    pub credit: Option<String>,
}

impl Reading {
    /// Whether pitch accent is known.
    pub fn has_pitch(&self) -> bool {
        !self.phrases.is_empty()
    }

    /// The pitch as words, per phrase `high-low (A-me)`: runs of equal pitch joined by `-`, the
    /// high ones in capitals. Phrases are separated by ` | `. `None` without pitch.
    pub fn pitch(&self) -> Option<String> {
        if !self.has_pitch() {
            return None;
        }
        let described: Vec<String> = self.phrases.iter().map(|p| describe_phrase(p)).collect();
        Some(described.join(" | "))
    }
}

/// `high-low (A-me)` for one phrase.
fn describe_phrase(moras: &[Mora]) -> String {
    let mut runs: Vec<(bool, String)> = Vec::new();
    for mora in moras {
        match runs.last_mut() {
            Some((high, text)) if *high == mora.high => text.push_str(&mora.romaji),
            _ => runs.push((mora.high, mora.romaji.clone())),
        }
    }
    let names: Vec<&str> = runs
        .iter()
        .map(|(high, _)| if *high { "high" } else { "low" })
        .collect();
    let shown: Vec<String> = runs
        .iter()
        .map(|(high, text)| {
            if *high {
                text.to_uppercase()
            } else {
                text.clone()
            }
        })
        .collect();
    format!("{} ({})", names.join("-"), shown.join("-"))
}

/// Which moras of a phrase of `count` moras with downstep `accent` are high. The first mora is
/// low unless the downstep is on it; the moras up to the downstep are high, the rest low; a
/// flat phrase (`accent == count`) stays high after the first mora.
pub fn tones(count: usize, accent: usize) -> Vec<bool> {
    (0..count)
        .map(|i| {
            if accent == 1 {
                i == 0
            } else if accent == 0 || accent >= count {
                i > 0
            } else {
                i > 0 && i < accent
            }
        })
        .collect()
}

/// The expected high/low pattern of a word whose reading `kana` has several moras and is ONE
/// accent phrase of the same length in `analyzer`'s reading of `text`. `None` when the pitch
/// cannot be told (no analyzer, several phrases, a different mora count): then none is checked.
pub fn word_tones(analyzer: &dyn Analyzer, text: &str, kana: &str) -> Option<Vec<bool>> {
    let analysis = analyzer.analyze(text).ok()?;
    let [phrase] = analysis.phrases.as_slice() else {
        return None;
    };
    let chars = crate::score::ctc::to_hiragana(kana);
    let count = crate::score::ctc::moras(&chars).len();
    (count >= 2 && phrase.moras.len() == count).then(|| tones(count, phrase.accent))
}

/// The kana to speak for `text` when the voice would read it another way than the pack's `kana`
/// (日本 as にっぽん, the pack says にほん): the scorer grades `kana`, so the learner must hear
/// it. `None` when the voice reads it the same way, when `text` is kana already, or when the
/// voice cannot say.
pub fn spoken_kana(analyzer: &dyn Analyzer, text: &str, kana: &str) -> Option<String> {
    if romaji::is_kana(text) {
        return None;
    }
    let analysis = analyzer.analyze(text).ok()?;
    let voiced: String = analysis
        .phrases
        .iter()
        .flat_map(|p| p.moras.iter())
        .map(|m| romaji::hiragana(m))
        .collect();
    // A long vowel written ー or with its vowel (おう, おお) is one sound.
    let sound = |s: &str| romaji::to_romaji(s).replace("ou", "oo").replace("ei", "ee");
    (!voiced.is_empty() && sound(&voiced) != sound(kana)).then(|| kana.to_owned())
}

/// The romaji of each mora of a phrase (kana in hiragana). A small `っ` shows the consonant it
/// doubles and `ー` the vowel it repeats, so the pieces join into the word's romaji.
fn mora_romaji(kana: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(kana.len());
    for (i, mora) in kana.iter().enumerate() {
        let text = match mora.as_str() {
            "っ" => {
                let next = kana.get(i + 1).map(|m| romaji::to_romaji(m));
                match next.as_deref() {
                    Some(r) if r.starts_with("ch") => "t".to_owned(),
                    Some(r) => r
                        .chars()
                        .next()
                        .filter(|c| !"aiueo".contains(*c))
                        .map(String::from)
                        .unwrap_or_default(),
                    None => String::new(),
                }
            }
            "ー" => out
                .iter()
                .rev()
                .find_map(|r| r.chars().last())
                .filter(|c| "aiueo".contains(*c))
                .map(String::from)
                .unwrap_or_default(),
            other => romaji::to_romaji(other),
        };
        out.push(text);
    }
    out
}

/// The reading of `text`: from `analyzer` when there is one and it works, else from the pack,
/// else the text itself.
pub fn read(text: &str, analyzer: Option<&dyn Analyzer>, pack: &Pack) -> Reading {
    if let Some(analyzer) = analyzer {
        match analyzer.analyze(text) {
            Ok(analysis) if !analysis.phrases.is_empty() => return from_analysis(analysis),
            Ok(_) => {}
            Err(error) => tracing::debug!(%error, "no VOICEVOX reading; using the pack"),
        }
    }
    fallback(text, pack)
}

fn from_analysis(analysis: Analysis) -> Reading {
    let mut kana = String::new();
    let mut phrases = Vec::new();
    for phrase in &analysis.phrases {
        let hira: Vec<String> = phrase.moras.iter().map(|m| romaji::hiragana(m)).collect();
        let romajis = mora_romaji(&hira);
        let high = tones(hira.len(), phrase.accent);
        kana.extend(hira.iter().map(String::as_str));
        phrases.push(
            hira.into_iter()
                .zip(romajis)
                .zip(high)
                .map(|((kana, romaji), high)| Mora { kana, high, romaji })
                .collect(),
        );
    }
    let romaji = Some(romaji::to_romaji(&kana));
    Reading {
        kana,
        romaji,
        phrases,
        credit: analysis.credit,
    }
}

/// No voice: the pack's reading for a pack word, else the text.
fn fallback(text: &str, pack: &Pack) -> Reading {
    let text = text.trim();
    let (kana, romaji) = match pack.find(text) {
        Some(v) => {
            let romaji = if v.romaji.is_empty() {
                romaji::to_romaji(&v.reading)
            } else {
                v.romaji.clone()
            };
            (v.reading.clone(), Some(romaji))
        }
        None if romaji::is_kana(text) => (romaji::hiragana(text), Some(romaji::to_romaji(text))),
        None => (text.to_owned(), None),
    };
    Reading {
        kana,
        romaji,
        phrases: Vec::new(),
        credit: None,
    }
}

#[cfg(test)]
pub(crate) mod fake {
    //! An analyzer for tests: a table of known texts.
    use super::*;

    /// Knows `雨`, `橋`/`箸` style words by a fixed table; fails for anything else.
    pub struct Fake;

    fn phrase(moras: &[&str], accent: usize) -> Phrase {
        Phrase {
            moras: moras.iter().map(|m| (*m).to_owned()).collect(),
            accent,
        }
    }

    impl Analyzer for Fake {
        fn analyze(&self, text: &str) -> Result<Analysis, String> {
            let phrases = match text {
                "雨" => vec![phrase(&["ア", "メ"], 1)],
                "箸" => vec![phrase(&["ハ", "シ"], 1)],
                "橋" => vec![phrase(&["ハ", "シ"], 2)],
                "花" => vec![phrase(&["ハ", "ナ"], 2)],
                "名前" => vec![phrase(&["ナ", "マ", "エ"], 3)],
                "日本" => vec![phrase(&["ニ", "ッ", "ポ", "ン"], 2)],
                "先生" => vec![phrase(&["セ", "ン", "セ", "ー"], 3)],
                "切手" => vec![phrase(&["キ", "ッ", "テ"], 1)],
                "コーヒー" => vec![phrase(&["コ", "ー", "ヒ", "ー"], 3)],
                "おはようございます" => vec![
                    phrase(&["オ", "ハ", "ヨ", "ー"], 2),
                    phrase(&["ゴ", "ザ", "イ", "マ", "ス"], 5),
                ],
                _ => return Err("unknown to the fake".into()),
            };
            Ok(Analysis {
                phrases,
                credit: Some("VOICEVOX:No.7".into()),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::Fake;
    use super::*;
    use crate::content::pack;

    #[test]
    fn tones_follow_the_downstep() {
        // atamadaka: only the first is high
        assert_eq!(tones(2, 1), [true, false]);
        assert_eq!(tones(3, 1), [true, false, false]);
        // heiban: low then high
        assert_eq!(tones(3, 3), [false, true, true]);
        assert_eq!(tones(2, 2), [false, true]);
        // nakadaka and odaka-like drops inside
        assert_eq!(tones(4, 2), [false, true, false, false]);
        assert_eq!(tones(4, 3), [false, true, true, false]);
        // a single mora with the drop on it is high
        assert_eq!(tones(1, 1), [true]);
        assert!(tones(0, 0).is_empty());
    }

    #[test]
    fn word_tones_need_one_phrase_of_the_same_length() {
        assert_eq!(word_tones(&Fake, "雨", "あめ"), Some(vec![true, false]));
        assert_eq!(word_tones(&Fake, "橋", "はし"), Some(vec![false, true]));
        assert_eq!(
            word_tones(&Fake, "名前", "なまえ"),
            Some(vec![false, true, true])
        );
        // another mora count, two phrases, one mora, an unknown word
        assert_eq!(word_tones(&Fake, "雨", "あめあめ"), None);
        assert_eq!(
            word_tones(&Fake, "おはようございます", "おはようございます"),
            None
        );
        assert_eq!(word_tones(&Fake, "謎", "なぞ"), None);
    }

    #[test]
    fn the_voice_is_told_the_pack_reading_only_when_it_would_read_the_word_another_way() {
        // The voice reads 日本 as にっぽん; the scorer grades にほん.
        assert_eq!(
            spoken_kana(&Fake, "日本", "にほん").as_deref(),
            Some("にほん")
        );
        // Same sound, written another way (せんせい / せんせー): nothing to change.
        assert_eq!(spoken_kana(&Fake, "先生", "せんせい"), None);
        assert_eq!(spoken_kana(&Fake, "雨", "あめ"), None);
        // Kana, and words the voice cannot read, are left alone.
        assert_eq!(spoken_kana(&Fake, "あめ", "あめ"), None);
        assert_eq!(spoken_kana(&Fake, "謎", "なぞ"), None);
    }

    #[test]
    fn a_word_gets_its_reading_romaji_and_pitch() {
        let r = read("雨", Some(&Fake), pack());
        assert_eq!(r.kana, "あめ");
        assert_eq!(r.romaji.as_deref(), Some("ame"));
        assert_eq!(r.pitch().as_deref(), Some("high-low (A-me)"));
        assert_eq!(r.credit.as_deref(), Some("VOICEVOX:No.7"));
        let highs: Vec<bool> = r.phrases[0].iter().map(|m| m.high).collect();
        assert_eq!(highs, [true, false]);
    }

    #[test]
    fn heiban_and_nakadaka_words() {
        assert_eq!(
            read("箸", Some(&Fake), pack()).pitch().as_deref(),
            Some("high-low (HA-shi)")
        );
        assert_eq!(
            read("橋", Some(&Fake), pack()).pitch().as_deref(),
            Some("low-high (ha-SHI)")
        );
        assert_eq!(
            read("名前", Some(&Fake), pack()).pitch().as_deref(),
            Some("low-high (na-MAE)")
        );
    }

    #[test]
    fn small_tsu_and_long_marks_join_into_the_romaji() {
        let r = read("切手", Some(&Fake), pack());
        assert_eq!(r.kana, "きって");
        assert_eq!(r.romaji.as_deref(), Some("kitte"));
        assert_eq!(r.pitch().as_deref(), Some("high-low (KI-tte)"));
        let coffee = read("コーヒー", Some(&Fake), pack());
        assert_eq!(coffee.kana, "こーひー");
        assert_eq!(coffee.romaji.as_deref(), Some("koohii"));
        assert_eq!(coffee.pitch().as_deref(), Some("low-high-low (ko-OHI-i)"));
    }

    #[test]
    fn several_phrases_are_described_one_after_the_other() {
        let r = read("おはようございます", Some(&Fake), pack());
        assert_eq!(r.phrases.len(), 2);
        assert_eq!(
            r.pitch().as_deref(),
            Some("low-high-low (o-HA-yoo) | low-high (go-ZAIMASU)")
        );
        assert_eq!(r.kana, "おはよーございます");
    }

    #[test]
    fn without_a_working_analyzer_the_pack_reading_is_used() {
        let r = read("ありがとう", Some(&Fake), pack());
        assert_eq!(r.kana, "ありがとう");
        assert_eq!(r.romaji.as_deref(), Some("arigatou"));
        assert!(!r.has_pitch());
        assert_eq!(r.pitch(), None);
        assert_eq!(r.credit, None);
        let none = read("またあした", None, pack());
        assert_eq!(none.kana, "またあした");
        assert_eq!(none.romaji.as_deref(), Some("mata ashita"));
    }

    #[test]
    fn a_pack_word_with_kanji_shows_its_reading() {
        let r = read("また明日", None, pack());
        assert_eq!(r.kana, "またあした");
        assert_eq!(r.romaji.as_deref(), Some("mata ashita"));
    }

    #[test]
    fn unknown_text_is_shown_as_it_is_and_never_fails() {
        let kanji = read("謎の言葉", None, pack());
        assert_eq!(kanji.kana, "謎の言葉");
        assert_eq!(kanji.romaji, None);
        let katakana = read("パパパ", None, pack());
        assert_eq!(katakana.kana, "ぱぱぱ");
        assert_eq!(katakana.romaji.as_deref(), Some("papapa"));
    }
}
