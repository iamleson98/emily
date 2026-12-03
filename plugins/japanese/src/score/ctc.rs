//! Scoring an attempt against a known target, from the model's frame probabilities.
//!
//! Ported from the Phase 0 bench (`tools/pronounce-ja/bench.py`). The model hears hiragana
//! (CTC, one frame per 20 ms). The target is force-aligned (CTC Viterbi), and so is each likely
//! mistake ("competing mistakes": つ said as す, a long vowel cut short, い said as え...). A
//! mistake that explains the audio clearly better than the target, by more than a margin in log
//! likelihood, is reported. Free decoding alone is not used to judge: it raises false alarms.

use std::collections::HashMap;

use super::Limits;
use super::length::{self, Measured};
use super::pitch::{Pitch, PitchFault};
use crate::romaji;

/// Small kana that join the mora before them.
const SMALL: &str = "ゃゅょぁぃぅぇぉゎ";

/// The vowel rows.
const VOWEL_ROWS: [(char, &str); 5] = [
    ('a', "あかさたなはまやらわがざだばぱぁゃ"),
    ('i', "いきしちにひみりぎじぢびぴぃ"),
    ('u', "うくすつぬふむゆるぐずづぶぷぅゅ"),
    ('e', "えけせてねへめれげぜでべぺぇ"),
    ('o', "おこそとのほもよろをごぞどぼぽぉょ"),
];

/// The plain kana of each consonant row, in vowel order a i u e o (`-` = none).
const CONSONANT_ROWS: [&str; 15] = [
    "あいうえお",
    "かきくけこ",
    "さしすせそ",
    "たちつてと",
    "なにぬねの",
    "はひふへほ",
    "まみむめも",
    "や-ゆ-よ",
    "らりるれろ",
    "わ---を",
    "がぎぐげご",
    "ざじずぜぞ",
    "だぢづでど",
    "ばびぶべぼ",
    "ぱぴぷぺぽ",
];

/// Likely confusions of a single kana, beyond voicing.
const CONFUSE: [(char, &[&str]); 14] = [
    ('つ', &["す", "ちゅ", "ず"]),
    ('ず', &["じゅ", "ぞ"]),
    ('づ', &["じゅ", "ぞ"]),
    ('ざ', &["じゃ"]),
    ('ぜ', &["じぇ"]),
    ('ぞ', &["じょ"]),
    ('ひ', &["し"]),
    ('し', &["ひ"]),
    ('ふ', &["ほ", "ぷ"]),
    ('ら', &["だ", "な"]),
    ('り', &["ぢ", "に"]),
    ('る', &["づ", "ぬ"]),
    ('れ', &["で", "ね"]),
    ('ろ', &["ど", "の"]),
];

const UNVOICED: &str = "かきくけこさしすせそたちつてとはひふへほ";
const VOICED: &str = "がぎぐげござじずぜぞだぢづでどばびぶべぼ";
/// A vowel followed by one of these may wrongly gain a small っ.
const NEEDS_PAUSE: &str = "かきくけこさしすせそたちつてとぱぴぷぺぽ";

/// Targets with at most this many moras are also checked against every kana of the same row
/// and column (a beginner's kana drill: い said as え, し as さ). On longer words this raised
/// false alarms on right takes (かき, びる), so it is for single kana only.
const WIDE_CHECK_MORAS: usize = 1;

pub(super) fn vowel_of(c: char) -> Option<char> {
    VOWEL_ROWS
        .iter()
        .find(|(_, chars)| chars.contains(c))
        .map(|(v, _)| *v)
}

fn vowel_kana(v: char) -> char {
    match v {
        'a' => 'あ',
        'i' => 'い',
        'u' => 'う',
        'e' => 'え',
        _ => 'お',
    }
}

fn voicing_partner(c: char) -> Option<char> {
    let pos = |s: &str| s.chars().position(|x| x == c);
    if let Some(i) = pos(UNVOICED) {
        return VOICED.chars().nth(i);
    }
    pos(VOICED).and_then(|i| UNVOICED.chars().nth(i))
}

/// Katakana to hiragana; everything that is not hiragana (or ー) is dropped.
pub fn to_hiragana(text: &str) -> Vec<char> {
    text.chars()
        .map(|c| match c as u32 {
            0x30A1..=0x30F6 => char::from_u32(c as u32 - 0x60).unwrap_or(c),
            _ => c,
        })
        .filter(|&c| ('ぁ'..='ゖ').contains(&c) || c == 'ー')
        .collect()
}

/// The moras of `kana` as `(start, end)` character spans.
pub fn moras(kana: &[char]) -> Vec<(usize, usize)> {
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for (i, &c) in kana.iter().enumerate() {
        match spans.last_mut() {
            Some(last) if SMALL.contains(c) => last.1 = i + 1,
            _ => spans.push((i, i + 1)),
        }
    }
    spans
}

/// Above this share of the longer romaji changed, what was heard is not an attempt at a target
/// of two or more moras. Real wrong attempts at words sat near 0.4 (こんにちは heard as
/// かんりちゅうは); garbage near 0.8 (じゃね heard as ざざああ).
const UNRELATED_ABOVE: f64 = 0.65;

/// Whether `c` can start a mora (a small kana, っ and ー cannot).
fn starts_mora(c: char) -> bool {
    !SMALL.contains(c) && c != 'っ' && c != 'ー'
}

/// The number of single-character edits that turn `a` into `b`.
fn edit_distance(a: &[char], b: &[char]) -> usize {
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, &x) in a.iter().enumerate() {
        let mut diag = row[0];
        row[0] = i + 1;
        for (j, &y) in b.iter().enumerate() {
            let up = row[j + 1];
            row[j + 1] = (diag + usize::from(x != y)).min(up + 1).min(row[j] + 1);
            diag = up;
        }
    }
    row[b.len()]
}

/// A free decode of more moras than this, for a one-mora target, is a garble the learner did
/// not mean (た heard as はえへあいどんるいまんぶん), not a wrong sound.
const GARBLE_MORAS: usize = 3;

/// Whether `target` appears as one run inside `heard` (a right answer with noise around it).
fn contains_run(heard: &[char], target: &[char]) -> bool {
    !target.is_empty() && heard.windows(target.len()).any(|w| w == target)
}

/// Is what was heard (`heard`, the kana the model decoded on its own) clearly not an attempt at
/// `target`? Nothing, or only a stray small kana, is not an attempt. The target heard as one
/// run inside the noise is an attempt. A one-mora target accepts a short wrong sound (a beginner
/// says it with a tail or twice) but not a long garble of other kana that lacks it. A longer
/// target is unrelated when most of its romaji would have to change to give what was heard.
pub fn unrelated(heard: &str, target: &[char]) -> bool {
    let heard = to_hiragana(heard);
    let start = heard.iter().position(|&c| starts_mora(c));
    let Some(start) = start else {
        return true;
    };
    if contains_run(&heard, target) {
        return false;
    }
    if moras(target).len() <= 1 {
        let tail = &heard[start..];
        let sounded = moras(tail)
            .into_iter()
            .filter(|&(a, _)| long_kind(tail, a).is_none())
            .count();
        return sounded > GARBLE_MORAS;
    }
    let said: Vec<char> = romaji::to_romaji(&heard[start..].iter().collect::<String>())
        .chars()
        .collect();
    let want: Vec<char> = romaji::to_romaji(&target.iter().collect::<String>())
        .chars()
        .collect();
    let longest = said.len().max(want.len()).max(1);
    edit_distance(&said, &want) as f64 / longest as f64 > UNRELATED_ABOVE
}

/// Spellings the model may use for the sound at `kana[j]` (spelling vs sound: は read as わ,
/// a long vowel written ー or as the vowel).
fn equivalents(kana: &[char], j: usize) -> Vec<char> {
    let c = kana[j];
    let mut alt = vec![c];
    match c {
        'わ' => alt.push('は'),
        // Only inside a longer text: a lone は or へ is read as it is written.
        'は' if kana.len() > 1 => alt.push('わ'),
        'え' => alt.push('へ'),
        'へ' if kana.len() > 1 => alt.push('え'),
        'お' => alt.push('を'),
        'を' => alt.push('お'),
        'ず' => alt.push('づ'),
        'づ' => alt.push('ず'),
        'じ' => alt.push('ぢ'),
        'ぢ' => alt.push('じ'),
        _ => {}
    }
    let pv = j.checked_sub(1).and_then(|p| vowel_of(kana[p]));
    if let Some(pv) = pv {
        if c == 'ー' {
            alt.push(vowel_kana(pv));
        }
        if "あいうえお".contains(c) && vowel_of(c) == Some(pv) {
            alt.push('ー');
        }
        if pv == 'o' && "うお".contains(c) {
            alt.extend(['う', 'お', 'ー']);
        }
        if pv == 'e' && "いえ".contains(c) {
            alt.extend(['い', 'え', 'ー']);
        }
    }
    alt.sort_unstable();
    alt.dedup();
    alt
}

/// What kind of length mora `kana[j]` is, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Long {
    Geminate,
    Vowel,
    N,
}

pub(super) fn long_kind(kana: &[char], j: usize) -> Option<Long> {
    let c = kana[j];
    match c {
        'っ' => return Some(Long::Geminate),
        'ん' => return Some(Long::N),
        'ー' => return Some(Long::Vowel),
        _ => {}
    }
    let pv = j.checked_sub(1).and_then(|p| vowel_of(kana[p]))?;
    let own = vowel_of(c);
    ("あいうえお".contains(c)
        && (own == Some(pv) || (pv == 'o' && c == 'う') || (pv == 'e' && c == 'い')))
        .then_some(Long::Vowel)
}

/// A likely mistake: the kana as the learner might say it, the target mora it is about, and
/// what to tell them.
#[derive(Debug, Clone, PartialEq)]
pub struct Variant {
    /// The mistaken kana.
    pub kana: Vec<char>,
    /// Index of the target mora.
    pub mora: usize,
    /// What went wrong.
    pub fault: Fault,
}

/// What a learner did wrong on one mora.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    /// Said another sound (the kana they said).
    Sound(String),
    /// Left out the small っ pause.
    MissingPause,
    /// Added a small っ pause.
    ExtraPause,
    /// Cut a long vowel short.
    TooShort,
    /// Made a short vowel long.
    TooLong,
    /// Left out ん.
    MissingN,
    /// Split a sound like きょ into two (きよ).
    Split(String),
}

impl Fault {
    /// One short English phrase, with Japanese in 「」 so it is spoken in Japanese.
    pub fn describe(&self, mora: &str) -> String {
        match self {
            Self::Sound(said) => format!("that sounded like 「{said}」, not 「{mora}」"),
            Self::MissingPause => "add the little pause of the small 「っ」".to_owned(),
            Self::ExtraPause => format!("no pause after 「{mora}」"),
            Self::TooShort => format!("hold 「{mora}」 longer, it's a long sound"),
            Self::TooLong => format!("make 「{mora}」 short"),
            Self::MissingN => "don't drop the 「ん」".to_owned(),
            Self::Split(said) => format!("「{mora}」 is one sound, you said 「{said}」"),
        }
    }
}

/// Every plain kana sharing the consonant or the vowel of `head` (for short targets).
fn neighbours(head: char) -> Vec<char> {
    let mut out = Vec::new();
    for row in CONSONANT_ROWS {
        let chars: Vec<char> = row.chars().collect();
        if let Some(i) = chars.iter().position(|&c| c == head) {
            out.extend(chars.iter().copied().filter(|&c| c != '-' && c != head));
            for other in CONSONANT_ROWS {
                if let Some(&c) = other.chars().collect::<Vec<_>>().get(i)
                    && c != '-'
                    && c != head
                {
                    out.push(c);
                }
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Kana spelled differently but said the same (じ/ぢ, ず/づ, お/を): saying one for the other is
/// not a mistake.
fn sounds_alike(target: char, said: &str) -> bool {
    let mut chars = said.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else {
        return false;
    };
    [('じ', 'ぢ'), ('ず', 'づ'), ('お', 'を')]
        .iter()
        .any(|&(a, b)| (target == a && c == b) || (target == b && c == a))
}

/// Which of ゃゅょ `tail` is, when it is exactly one of them.
fn yoon_index(tail: &[char]) -> Option<usize> {
    match tail {
        [small] => "ゃゅょ".chars().position(|c| c == *small),
        _ => None,
    }
}

/// The likely mistakes for `kana`.
pub fn variants(kana: &[char]) -> Vec<Variant> {
    let spans = moras(kana);
    let wide = spans.len() <= WIDE_CHECK_MORAS;
    let mut out = Vec::new();
    for (mi, &(a, b)) in spans.iter().enumerate() {
        let mut put = |rep: &[char], fault: Fault, end: usize| {
            let mut v = kana[..a].to_vec();
            v.extend_from_slice(rep);
            v.extend_from_slice(&kana[end..]);
            if v != kana && !out.iter().any(|o: &Variant| o.kana == v) {
                out.push(Variant {
                    kana: v,
                    mora: mi,
                    fault,
                });
            }
        };
        match long_kind(kana, a) {
            Some(Long::Geminate) => put(&[], Fault::MissingPause, b),
            Some(Long::Vowel) => put(&[], Fault::TooShort, b),
            Some(Long::N) => put(&[], Fault::MissingN, b),
            None => {
                let head = kana[a];
                let tail = &kana[a + 1..b];
                let mut sounds: Vec<String> = CONFUSE
                    .iter()
                    .find(|(c, _)| *c == head)
                    .map(|(_, list)| list.iter().map(|s| (*s).to_owned()).collect())
                    .unwrap_or_default();
                sounds.extend(voicing_partner(head).map(String::from));
                if wide && tail.is_empty() {
                    sounds.extend(neighbours(head).into_iter().map(String::from));
                } else if wide && yoon_index(tail).is_some() {
                    // A lone きょ: another consonant with the same small kana (ちょ said as
                    // きょ), or the same consonant with another one (ちょ as ちゅ).
                    sounds.extend(
                        neighbours(head)
                            .into_iter()
                            .filter(|&c| vowel_of(c) == Some('i'))
                            .map(String::from),
                    );
                    if vowel_of(head) == Some('i') {
                        sounds.extend(
                            "ゃゅょ"
                                .chars()
                                .filter(|c| !tail.contains(c))
                                .map(|c| format!("{head}{c}")),
                        );
                    }
                }
                for sound in sounds {
                    // A rival that sounds exactly like the target (じ and ぢ) is no fault.
                    if sound.chars().eq([head]) || sounds_alike(head, &sound) {
                        continue;
                    }
                    let mut rep: Vec<char> = sound.chars().collect();
                    if !sound.chars().any(|c| SMALL.contains(c)) {
                        rep.extend_from_slice(tail);
                    }
                    let said: String = rep.iter().collect();
                    put(&rep, Fault::Sound(said), b);
                }
                if let [small] = tail
                    && let Some(i) = "ゃゅょ".chars().position(|c| c == *small)
                {
                    let big = "やゆよ".chars().nth(i).unwrap_or('や');
                    put(&[head, big], Fault::Split(format!("{head}{big}")), b);
                    put(&[head], Fault::Sound(head.to_string()), b);
                }
                let v = vowel_of(kana[b - 1]);
                if v.is_some() && b < kana.len() && NEEDS_PAUSE.contains(kana[b]) {
                    let mut rep = kana[a..b].to_vec();
                    rep.push('っ');
                    put(&rep, Fault::ExtraPause, b);
                }
                // "Vowel too long" is not checked: on synthetic voices it raised 7 false alarms
                // for 1 real catch, and it matters least for a beginner.
            }
        }
    }
    out
}

/// Whether [`variants`] lists `said` as a wrong sound for the one-mora `target`: only then is
/// the rival's gain known on every take of the target.
pub fn lists(target: &str, said: &str) -> bool {
    let said: String = to_hiragana(said).iter().collect();
    variants(&to_hiragana(target))
        .iter()
        .any(|v| v.fault == Fault::Sound(said.clone()))
}

/// Frame log probabilities over blank (column 0) and the model's kana (the other columns),
/// normalised over those columns only.
#[derive(Debug, Clone)]
pub struct LogProbs {
    frames: usize,
    cols: usize,
    data: Vec<f32>,
    index: HashMap<char, usize>,
    alphabet: Vec<char>,
}

impl LogProbs {
    /// From raw logits `[frames][vocab]`: keep blank (`blank_id`) and `kana` (char, vocab id),
    /// then log-softmax over them.
    pub fn from_logits(
        logits: &[f32],
        vocab: usize,
        blank_id: usize,
        kana: &[(char, usize)],
    ) -> Self {
        let frames = logits.len().checked_div(vocab).unwrap_or(0);
        let cols = kana.len() + 1;
        let ids: Vec<usize> = std::iter::once(blank_id)
            .chain(kana.iter().map(|(_, id)| *id))
            .collect();
        let mut data = Vec::with_capacity(frames * cols);
        for t in 0..frames {
            let row = &logits[t * vocab..(t + 1) * vocab];
            let sub: Vec<f32> = ids
                .iter()
                .map(|&i| row.get(i).copied().unwrap_or(-1e9))
                .collect();
            let max = sub.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            let sum: f32 = sub.iter().map(|x| (x - max).exp()).sum();
            let log_sum = max + sum.ln();
            data.extend(sub.iter().map(|x| x - log_sum));
        }
        let alphabet: Vec<char> = std::iter::once('\0')
            .chain(kana.iter().map(|(c, _)| *c))
            .collect();
        let index = alphabet
            .iter()
            .enumerate()
            .skip(1)
            .map(|(i, &c)| (c, i))
            .collect();
        Self {
            frames,
            cols,
            data,
            index,
            alphabet,
        }
    }

    /// Number of frames.
    pub fn frames(&self) -> usize {
        self.frames
    }

    fn at(&self, t: usize, col: usize) -> f32 {
        self.data[t * self.cols + col]
    }

    /// For each target position, the best log probability per frame over its spellings.
    fn emissions(&self, kana: &[char]) -> Vec<Vec<f32>> {
        (0..kana.len())
            .map(|j| {
                let cols: Vec<usize> = equivalents(kana, j)
                    .iter()
                    .filter_map(|c| self.index.get(c).copied())
                    .collect();
                (0..self.frames)
                    .map(|t| {
                        cols.iter()
                            .map(|&c| self.at(t, c))
                            .fold(-30.0_f32, f32::max)
                    })
                    .collect()
            })
            .collect()
    }

    /// CTC Viterbi: the best log score of `kana`, and each character's first and last frame.
    pub fn align(&self, kana: &[char]) -> Alignment {
        let em = self.emissions(kana);
        viterbi(self.frames, |t| self.at(t, 0), &em, kana)
    }

    /// Greedy decoding: what the model heard on its own (for messages and "heard nothing").
    pub fn greedy(&self) -> String {
        self.greedy_frames().into_iter().map(|(c, _)| c).collect()
    }

    /// Greedy decoding with the frame each kana was heard at.
    pub fn greedy_frames(&self) -> Vec<(char, usize)> {
        let mut out = Vec::new();
        let mut prev = 0;
        for t in 0..self.frames {
            let best = (0..self.cols)
                .max_by(|&a, &b| self.at(t, a).total_cmp(&self.at(t, b)))
                .unwrap_or(0);
            if best != prev && best != 0 {
                out.push((self.alphabet[best], t));
            }
            prev = best;
        }
        out
    }
}

/// A forced alignment.
#[derive(Debug, Clone, PartialEq)]
pub struct Alignment {
    /// Total log likelihood (higher is better).
    pub score: f64,
    /// First frame of each target character.
    pub first: Vec<usize>,
    /// Last frame of each target character.
    pub last: Vec<usize>,
}

fn viterbi(
    frames: usize,
    blank: impl Fn(usize) -> f32,
    em: &[Vec<f32>],
    kana: &[char],
) -> Alignment {
    const NEG: f64 = -1e18;
    let n = kana.len();
    let states = 2 * n + 1;
    if frames == 0 {
        return Alignment {
            score: NEG,
            first: vec![0; n],
            last: vec![0; n],
        };
    }
    let emit = |t: usize, s: usize| -> f64 {
        if s.is_multiple_of(2) {
            f64::from(blank(t))
        } else {
            f64::from(em[(s - 1) / 2][t])
        }
    };
    let skip: Vec<bool> = (0..states)
        .map(|s| s >= 3 && s % 2 == 1 && kana[(s - 1) / 2] != kana[(s - 3) / 2])
        .collect();
    let mut dp = vec![NEG; states];
    dp[0] = emit(0, 0);
    if n > 0 {
        dp[1] = emit(0, 1);
    }
    let mut back = vec![0u8; frames * states];
    for t in 1..frames {
        let mut next = vec![NEG; states];
        for s in 0..states {
            let mut best = dp[s];
            let mut arg = 0u8;
            if s >= 1 && dp[s - 1] > best {
                best = dp[s - 1];
                arg = 1;
            }
            if skip[s] && dp[s - 2] > best {
                best = dp[s - 2];
                arg = 2;
            }
            next[s] = best + emit(t, s);
            back[t * states + s] = arg;
        }
        dp = next;
    }
    let mut s = if n == 0 || dp[states - 1] >= dp[states - 2] {
        states - 1
    } else {
        states - 2
    };
    let score = dp[s];
    let mut first = vec![usize::MAX; n];
    let mut last = vec![usize::MAX; n];
    for t in (0..frames).rev() {
        if s % 2 == 1 {
            let j = (s - 1) / 2;
            if last[j] == usize::MAX {
                last[j] = t;
            }
            first[j] = t;
        }
        s -= usize::from(back[t * states + s]);
    }
    for j in 0..n {
        if first[j] == usize::MAX {
            first[j] = 0;
            last[j] = 0;
        }
    }
    Alignment { score, first, last }
}

/// What the learner said that is wrong, by priority: sounds first, then length, then pitch.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict<'a> {
    /// Nothing to correct.
    Fine,
    /// A wrong sound on this mora.
    Sound(usize, &'a Fault),
    /// A long vowel, っ or ん too short on this mora.
    Length(usize, &'a Fault),
    /// The pitch goes the wrong way.
    Pitch(PitchFault),
    /// What was heard is not an attempt at the target (see [`unrelated`]): nothing here is a
    /// fault of the learner's, so it is not graded.
    Unrelated,
}

/// The result of checking one attempt.
#[derive(Debug, Clone, PartialEq)]
pub struct Check {
    /// What the model heard on its own (hiragana; may be empty).
    pub heard: String,
    /// For each target mora: the best competing mistake's gain over the target (0 = none
    /// better), and that mistake.
    pub moras: Vec<(f64, Option<Fault>)>,
    /// For each target mora: its first frame (20 ms) and the frame where the next one starts.
    pub spans: Vec<(usize, usize)>,
    /// For each target mora: how long it was against the typical mora, if it is a length mora.
    pub lengths: Vec<Option<Measured>>,
    /// The pitch, when it was measured (set by the scorer, not by [`check`]).
    pub pitch: Option<Pitch>,
    /// What was heard is not an attempt at the target (see [`unrelated`]).
    pub unrelated: bool,
    /// The target as scored (hiragana).
    pub target: String,
    /// Every wrong-sound rival that was tried: (target mora, the kana said, gain over the
    /// target, which may be below 0). Kana and numbers only.
    pub rivals: Vec<(usize, String, f64)>,
    /// The faults that are not a wrong sound, with their gain (a yoon split in two, a っ added):
    /// tuning does not touch them, but must not lose them.
    pub faults: Vec<(usize, Fault, f64)>,
    /// The rival [`Check::tuned`] settled on, for a one-mora target.
    pub picked: Option<Picked>,
}

/// The wrong sound that decided a tuned check on a one-mora target.
#[derive(Debug, Clone, PartialEq)]
pub struct Picked {
    /// The pair, `が>あ` (target, what was said), in scored hiragana.
    pub pair: String,
    /// Its gain over the target before tuning.
    pub raw: f64,
    /// What tuning took off it.
    pub extra: f64,
    /// The learner's own takes of the target overlap this rival, so the sound is taught.
    pub mixed: bool,
}

impl Check {
    /// The worst mora above `margin`: its index, and the fault. Sounds only.
    pub fn worst(&self, margin: f64) -> Option<(usize, &Fault)> {
        self.moras
            .iter()
            .enumerate()
            .filter_map(|(i, (gain, fault))| Some((i, *gain, fault.as_ref()?)))
            .filter(|(_, gain, _)| *gain > margin)
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _, fault)| (i, fault))
    }

    /// Whether every sound is fine at `margin`.
    pub fn passed(&self, margin: f64) -> bool {
        self.worst(margin).is_none()
    }

    /// The length mora cut shortest, if one is too short at `limits` (see [`length`]).
    pub fn length_fault(&self, limits: &Limits) -> Option<(usize, &Fault)> {
        self.lengths
            .iter()
            .enumerate()
            .filter_map(|(i, m)| {
                let m = m.as_ref()?;
                let gain = self.moras.get(i).map_or(0.0, |g| g.0);
                length::too_short(m, gain, limits).then_some((i, m.ratio, &m.fault))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _, fault)| (i, fault))
    }

    /// The first thing to correct: a sound, else a length, else the pitch. Audio that is not
    /// an attempt at all comes first.
    pub fn verdict(&self, limits: &Limits) -> Verdict<'_> {
        if self.unrelated {
            return Verdict::Unrelated;
        }
        if let Some((mora, fault)) = self.worst(limits.margin) {
            return Verdict::Sound(mora, fault);
        }
        if let Some((mora, fault)) = self.length_fault(limits) {
            return Verdict::Length(mora, fault);
        }
        match self.pitch.as_ref().and_then(|p| p.fault(limits.pitch_st)) {
            Some(fault) => Verdict::Pitch(fault),
            None => Verdict::Fine,
        }
    }

    /// This check with the learner's per-pair tuning applied (see [`super::tune`]): on a one-mora
    /// target each wrong-sound rival loses its pair's extra margin, and the best one left decides
    /// the sound. Length, pitch, [`Check::unrelated`] and words are not touched, and neither are
    /// the limits. `margin` is the strictness margin, which scales the extra.
    pub fn tuned(&self, tuning: &super::Tuning, margin: f64) -> Check {
        let mut out = self.clone();
        if self.moras.len() != 1 {
            return out;
        }
        // A fault that is not a wrong sound (a flattened yoon is a Sound; a っ is not) stays as
        // it was.
        let mut best: (f64, Option<Fault>, Option<Picked>) = (0.0, None, None);
        for (_, fault, gain) in self.faults.iter().filter(|f| f.0 == 0) {
            if *gain > best.0 {
                best = (*gain, Some(fault.clone()), None);
            }
        }
        let picked = |said: &str, raw: f64| Picked {
            pair: super::tune::pair_key(&self.target, said),
            raw,
            extra: tuning.extra(&self.target, said, margin),
            mixed: tuning.is_mixed(&self.target, said),
        };
        for (_, said, gain) in self.rivals.iter().filter(|r| r.0 == 0) {
            let candidate = picked(said, *gain);
            let adjusted = gain - candidate.extra;
            if adjusted > best.0 {
                best = (adjusted, Some(Fault::Sound(said.clone())), Some(candidate));
            }
        }
        out.moras[0] = (best.0, best.1);
        out.picked = best.2.or_else(|| {
            // Nothing was flagged: the rival that came closest, for the log.
            self.rivals
                .iter()
                .filter(|r| r.0 == 0)
                .max_by(|a, b| a.2.total_cmp(&b.2))
                .map(|(_, said, gain)| picked(said, *gain))
        });
        out
    }

    /// The smallest length ratio of any length mora (for the log).
    pub fn worst_ratio(&self) -> Option<f64> {
        self.lengths
            .iter()
            .flatten()
            .map(|m| m.ratio)
            .min_by(f64::total_cmp)
    }
}

/// Where each target mora starts: its first token's first frame, up to the next mora's start
/// (the last mora ends after its last frame). `moras` are the character spans of
/// [`moras`].
fn mora_frames(al: &Alignment, moras: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let starts: Vec<usize> = moras.iter().map(|&(a, _)| al.first[a]).collect();
    moras
        .iter()
        .enumerate()
        .map(|(i, &(_, b))| {
            let end = starts
                .get(i + 1)
                .copied()
                .unwrap_or_else(|| al.last[b - 1] + 1);
            (starts[i], end.max(starts[i]))
        })
        .collect()
}

/// Heard rivals are used on targets of up to this many moras (kana, words). On a sentence the
/// frame windows drift and the model's slips on right takes became false alarms (bench: 14 of 55
/// right takes flagged).
const HEARD_RIVAL_MAX_MORAS: usize = 8;

/// The sounds the model heard on its own inside each target mora, as a rival of that mora: what
/// the learner seems to have said instead. `decoded` is the free decode with frames, `frames`
/// where each target mora sits (see [`mora_frames`]). The first mora also takes what was heard
/// before it, the last what came after. Pure lengthening (ー, a repeated vowel) and a trailing
/// ん or っ are not a different sound. A rival is one full mora (nothing made of two moras, a lone
/// small kana, or a mora heard right with a tail or inside noise), and in a word it must have
/// another vowel than the target mora, or drop its consonant (see the note in the body). Length moras have their
/// own checks, and sentences are left out ([`HEARD_RIVAL_MAX_MORAS`]).
fn heard_rivals(
    kana: &[char],
    decoded: &[(char, usize)],
    frames: &[(usize, usize)],
) -> Vec<Variant> {
    let spans = moras(kana);
    let mut out = Vec::new();
    if spans.len() > HEARD_RIVAL_MAX_MORAS {
        return out;
    }
    for (mi, &(a, b)) in spans.iter().enumerate() {
        if long_kind(kana, a).is_some() {
            continue;
        }
        let from = if mi == 0 { 0 } else { frames[mi].0 };
        let to = frames.get(mi + 1).map_or(usize::MAX, |f| f.0);
        let heard: Vec<char> = decoded
            .iter()
            .filter(|&&(_, t)| (from..to).contains(&t))
            .map(|&(c, _)| c)
            .collect();
        let mut sounds: Vec<&[char]> = Vec::new();
        for (x, y) in moras(&heard) {
            if long_kind(&heard, x) != Some(Long::Vowel) {
                sounds.push(&heard[x..y]);
            }
        }
        while sounds
            .last()
            .is_some_and(|m| matches!(long_kind(m, 0), Some(Long::N | Long::Geminate)))
        {
            sounds.pop();
        }
        // One full mora only: a lone small kana, or two or more moras, is the model's noise.
        let [rep] = sounds.as_slice() else {
            continue;
        };
        if SMALL.contains(rep[0]) || *rep == &kana[a..b] {
            continue;
        }
        // In a word, a rival that differs only in the consonant (び heard as み, ほ as ぽ) is
        // what the model does to right takes, so only a different vowel counts there, or a
        // dropped consonant (が heard as あ). A lone kana is drilled for that very mistake, so
        // it takes any sound.
        if spans.len() > 1
            && vowel_of(rep[rep.len() - 1]) == vowel_of(kana[b - 1])
            && !"あいうえお".contains(rep[0])
        {
            continue;
        }
        let rep = rep.to_vec();
        let mut v = kana[..a].to_vec();
        v.extend_from_slice(&rep);
        v.extend_from_slice(&kana[b..]);
        if v != kana {
            out.push(Variant {
                kana: v,
                mora: mi,
                fault: Fault::Sound(rep.iter().collect()),
            });
        }
    }
    out
}

/// Whether `kana` is a lone は or へ, which is read as it is written (see [`equivalents`]): the
/// held form of a rival, or of the target, would be read as わ or え and flag a right take.
fn lone_particle(kana: &[char]) -> bool {
    matches!(kana, ['は' | 'へ'])
}

/// How well `kana` explains the audio. A one-mora target (or rival) is also tried with its own
/// vowel as a second token (が then あ), and the better of the two counts: a learner who holds
/// the vowel gives the model an onset and then a vowel peak, which a single token cannot use
/// while a bare-vowel rival can. A plain vowel needs no such help.
fn fair_score(lp: &LogProbs, kana: &[char]) -> f64 {
    let plain = lp.align(kana).score;
    let spans = moras(kana);
    let (Some(&(a, _)), 1) = (spans.first(), spans.len()) else {
        return plain;
    };
    let Some(vowel) = kana.last().and_then(|&c| vowel_of(c)) else {
        return plain;
    };
    // A plain vowel needs no help; は and へ would be read as わ and え once there is a second
    // token (see [`equivalents`]), which a lone one is not.
    if kana.len() == 1 && "あいうえおはへ".contains(kana[a]) {
        return plain;
    }
    let mut held = kana.to_vec();
    held.push(vowel_kana(vowel));
    plain.max(lp.align(&held).score)
}

/// Check an attempt at `kana` (hiragana).
pub fn check(lp: &LogProbs, kana: &[char]) -> Check {
    let aligned = lp.align(kana);
    // A lone は or へ is judged as before: no held forms for it or for its rivals.
    let fair = !lone_particle(kana);
    let base = if fair {
        fair_score(lp, kana).max(aligned.score)
    } else {
        aligned.score
    };
    let spans = moras(kana);
    let frames = mora_frames(&aligned, &spans);
    let decoded = lp.greedy_frames();
    let mut out: Vec<(f64, Option<Fault>)> = vec![(0.0, None); spans.len()];
    let mut tried: Vec<(usize, String, f64)> = Vec::new();
    let mut other: Vec<(usize, Fault, f64)> = Vec::new();
    let rivals = variants(kana)
        .into_iter()
        .chain(heard_rivals(kana, &decoded, &frames));
    for v in rivals {
        let score = if fair {
            fair_score(lp, &v.kana)
        } else {
            lp.align(&v.kana).score
        };
        let gain = score - base;
        if let Fault::Sound(said) = &v.fault {
            tried.push((v.mora, said.clone(), gain));
        } else if gain > 0.0 {
            other.push((v.mora, v.fault.clone(), gain));
        }
        if gain > out[v.mora].0 {
            out[v.mora] = (gain, Some(v.fault));
        }
    }
    let heard: String = decoded.iter().map(|&(c, _)| c).collect();
    Check {
        unrelated: unrelated(&heard, kana),
        heard,
        lengths: length::measure(kana, &frames),
        spans: frames,
        moras: out,
        pitch: None,
        target: kana.iter().collect(),
        rivals: tried,
        faults: other,
        picked: None,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn k(text: &str) -> Vec<char> {
        to_hiragana(text)
    }

    /// The alphabet the tests use (column order = this order after blank).
    pub(crate) const ALPHABET: &str = "あいうえおかきくけこさしすせそたちつてとなにぬねのはひふへほまみむめもやゆよらりるれろわをんがぎぐげござじずぜぞだぢづでどばびぶべぼぱぴぷぺぽゃゅょっー";

    /// Log probs that strongly say `spoken`: each char for 3 frames, blank between.
    pub(crate) fn speaking(spoken: &str) -> LogProbs {
        let parts: Vec<(char, usize)> = spoken.chars().map(|c| (c, 3)).collect();
        speaking_timed(&parts)
    }

    /// `target` heard as `spoken` at a human pace (8 frames, 160 ms, a mora), with `stretch` more
    /// frames held after one mora: (mora, frames).
    pub(crate) fn paced(target: &str, spoken: &str, stretch: Option<(usize, usize)>) -> Check {
        let mut check = check(&speaking(spoken), &to_hiragana(target));
        let mut shift = 0;
        for (i, span) in check.spans.iter_mut().enumerate() {
            let extra = stretch.filter(|s| s.0 == i).map_or(0, |s| s.1);
            *span = (span.0 * 2 + shift, span.1 * 2 + shift + extra);
            shift += extra;
        }
        check
    }

    /// Like [`speaking`], with each char held for its own number of frames.
    pub(crate) fn speaking_timed(parts: &[(char, usize)]) -> LogProbs {
        let alphabet: Vec<(char, usize)> = ALPHABET
            .chars()
            .enumerate()
            .map(|(i, c)| (c, i + 1))
            .collect();
        let vocab = alphabet.len() + 1;
        let mut logits = Vec::new();
        let mut frame = |hot: usize| {
            let mut row = vec![0.0_f32; vocab];
            row[hot] = 12.0;
            logits.extend(row);
        };
        frame(0);
        for &(c, frames) in parts {
            let id = alphabet.iter().find(|(x, _)| *x == c).unwrap().1;
            for _ in 0..frames {
                frame(id);
            }
            frame(0);
        }
        frame(0);
        LogProbs::from_logits(&logits, vocab, 0, &alphabet)
    }

    #[test]
    fn moras_join_small_kana() {
        assert_eq!(moras(&k("きょう")), [(0, 2), (2, 3)]);
        assert_eq!(moras(&k("キッテ")), [(0, 1), (1, 2), (2, 3)]);
    }

    #[test]
    fn each_mora_gets_its_frames_from_the_alignment() {
        // Frame 0 is blank, then each char for 3 frames and a blank.
        let result = check(&speaking("あいう"), &k("あいう"));
        assert_eq!(result.spans, [(1, 5), (5, 9), (9, 12)]);
        // A small kana joins its mora: きょ is one span.
        let result = check(&speaking("きょう"), &k("きょう"));
        assert_eq!(result.spans, [(1, 9), (9, 12)]);
        // An even attempt has no length problem; one with a squeezed vowel is measured short.
        let even = check(&speaking("おばあさんです"), &k("おばあさんです"));
        let ratio = even.lengths[2].as_ref().unwrap().ratio;
        assert!((0.9..=1.1).contains(&ratio), "{ratio}");
        assert_eq!(
            even.verdict(&crate::config::Strictness::Normal.limits()),
            Verdict::Fine
        );
    }

    #[test]
    fn a_right_attempt_passes() {
        for word in ["い", "こんにちは", "がっこう", "おばあさん", "きょう"] {
            let spoken = word.replace('は', "わ");
            let result = check(&speaking(&spoken), &k(word));
            assert!(result.passed(5.0), "{word}: {result:?}");
        }
    }

    #[test]
    fn kana_that_sound_the_same_pass_for_each_other() {
        for (target, said) in [
            ("ぢ", "じ"),
            ("じ", "ぢ"),
            ("づ", "ず"),
            ("ず", "づ"),
            ("を", "お"),
            ("お", "を"),
        ] {
            let result = check(&speaking(said), &k(target));
            assert!(result.passed(5.0), "{target} said as {said}: {result:?}");
        }
        // A different sound is still a fault.
        let result = check(&speaking("じ"), &k("ず"));
        assert!(!result.passed(5.0));
    }

    #[test]
    fn a_lone_ha_or_he_is_not_read_as_wa_or_e_but_the_particle_is() {
        for (target, said) in [("は", "わ"), ("へ", "え")] {
            let result = check(&speaking(said), &k(target));
            assert!(!result.passed(5.0), "{target} said as {said}");
        }
        for (target, said) in [("こんにちは", "こんにちわ"), ("へや", "えや")] {
            let result = check(&speaking(said), &k(target));
            assert!(result.passed(5.0), "{target} said as {said}: {result:?}");
        }
    }

    #[test]
    fn a_wrong_kana_is_named() {
        let result = check(&speaking("え"), &k("い"));
        assert_eq!(result.worst(5.0), Some((0, &Fault::Sound("え".into()))));
        let result = check(&speaking("さ"), &k("し"));
        assert_eq!(result.worst(5.0), Some((0, &Fault::Sound("さ".into()))));
        assert_eq!(result.heard, "さ");
    }

    #[test]
    fn length_mistakes_are_named() {
        let short = check(&speaking("おばさん"), &k("おばあさん"));
        assert_eq!(short.worst(5.0), Some((2, &Fault::TooShort)));
        let pause = check(&speaking("がこう"), &k("がっこう"));
        assert_eq!(pause.worst(5.0), Some((1, &Fault::MissingPause)));
        let split = check(&speaking("きよう"), &k("きょう"));
        assert_eq!(split.worst(5.0), Some((0, &Fault::Split("きよ".into()))));
    }

    #[test]
    fn long_words_are_not_checked_against_every_neighbour() {
        let many = variants(&k("い")).len();
        assert!(many > 15, "{many}");
        let few = variants(&k("ありがとう")).len();
        assert!(few < 20, "{few}");
    }

    #[test]
    fn what_is_not_an_attempt_is_unrelated_and_a_wrong_attempt_is_not() {
        // (target, heard) pairs from real sessions.
        let limits = crate::config::Strictness::Normal.limits();
        let not_attempts = [
            ("じゃね", "ざざああ"),
            ("またあした", "ゃ"),
            ("またあした", "じい"),
            ("た", "ゃ"),
        ];
        for (target, heard) in not_attempts {
            assert!(unrelated(heard, &k(target)), "{target} / {heard}");
            let result = check(&speaking(heard), &k(target));
            assert_eq!(result.verdict(&limits), Verdict::Unrelated, "{target}");
        }
        let attempts = [
            ("す", "しょう"),
            ("そ", "しゅ"),
            ("と", "きょう"),
            ("と", "じょう"),
            ("け", "けん"),
            ("か", "かあ"),
            ("き", "きい"),
            ("せ", "かああ"),
            ("に", "りい"),
            ("ぬ", "むんむん"),
            ("つ", "と"),
            ("こんにちは", "かんりちゅうは"),
            ("て", "でんてえ"),
        ];
        for (target, heard) in attempts {
            assert!(!unrelated(heard, &k(target)), "{target} / {heard}");
            let result = check(&speaking(heard), &k(target));
            assert_ne!(result.verdict(&limits), Verdict::Unrelated, "{target}");
        }
        // Nothing heard at all is not an attempt either.
        assert!(unrelated("", &k("あ")));
    }

    /// A sound fault named on this mora at the normal margin.
    fn sound_fault(spoken: &str, target: &str) -> Option<(usize, String)> {
        let result = check(&speaking(spoken), &k(target));
        match result.worst(5.0) {
            Some((i, Fault::Sound(said))) => Some((i, said.clone())),
            _ => None,
        }
    }

    #[test]
    fn a_wrong_sound_that_is_not_a_listed_mistake_is_still_caught() {
        // (target, heard, the mora at fault): from real sessions, which used to pass.
        let wrong = [
            ("ちょ", "きょう", 0),
            ("ちゅ", "きゅう", 0),
            ("みょ", "びょう", 0),
            ("ど", "るー", 0),
            ("いぬ", "えぬ", 0),
            ("と", "きょう", 0),
            ("こんにちは", "かんりちゅうは", 3),
        ];
        let limits = crate::config::Strictness::Normal.limits();
        for (target, heard, mora) in wrong {
            let result = check(&speaking(heard), &k(target));
            assert!(!result.passed(5.0), "{target} heard {heard}: {result:?}");
            assert!(
                matches!(result.verdict(&limits), Verdict::Sound(..)),
                "{target} heard {heard}"
            );
            let (i, _) = sound_fault(heard, target).unwrap_or_else(|| panic!("{target}"));
            assert_eq!(i, mora, "{target} heard {heard}");
        }
        // The word's fault is on the mora that was heard wrong.
        assert_eq!(sound_fault("いえ", "いぬ").map(|f| f.0), Some(1));
        assert_eq!(sound_fault("えぬ", "いぬ").map(|f| f.1), Some("え".into()));
    }

    #[test]
    fn right_answers_with_extra_length_or_a_tail_still_pass() {
        let right = [
            ("いぬ", "いぬ"),
            ("ちょ", "ちょ"),
            ("みょ", "みょ"),
            ("ど", "どう"),
            ("ど", "どー"),
            ("か", "かあ"),
            ("き", "きい"),
            ("いぬ", "いいぬ"),
            // A valid long vowel spelled another way.
            ("おとうさん", "おとおさん"),
            ("せんせい", "せんせえ"),
            ("こんにちは", "こんにちわ"),
            ("ほん", "ほんん"),
        ];
        for (target, heard) in right {
            let result = check(&speaking(heard), &k(target));
            assert!(result.passed(5.0), "{target} heard {heard}: {result:?}");
        }
    }

    #[test]
    fn a_lone_yoon_is_checked_against_its_neighbours() {
        let others = variants(&k("ちょ"));
        for said in ["きょ", "しょ", "ちゃ", "ちゅ"] {
            let said: Vec<char> = said.chars().collect();
            assert!(others.iter().any(|v| v.kana == said), "{said:?}");
        }
        // Not on a yoon inside a word (as with plain kana).
        assert!(variants(&k("ちょうど")).len() < 12);
    }

    #[test]
    fn a_long_garble_for_one_kana_is_not_graded_but_a_short_wrong_sound_is() {
        let limits = crate::config::Strictness::Normal.limits();
        let garble = ["はえへあいどんるいまんぶん", "あえいうえおかき"];
        for heard in garble {
            assert!(unrelated(heard, &k("た")), "{heard}");
            let result = check(&speaking(heard), &k("た"));
            assert_eq!(result.verdict(&limits), Verdict::Unrelated, "{heard}");
        }
        // Lengthening and ん do not add up to a garble.
        assert!(!unrelated("かあああ", &k("せ")));
        assert!(!unrelated("むんむんむん", &k("ぬ")));
        // The target inside a longer decode is an attempt.
        assert!(!unrelated("あえいうえおたかき", &k("た")));
        // The same for a word: the target as a run inside noise.
        assert!(!unrelated("はいいあけけはいい", &k("はい")));
        let result = check(&speaking("はいいあけけはいい"), &k("はい"));
        assert_ne!(result.verdict(&limits), Verdict::Unrelated);
        // Real garbage for a word is still unrelated.
        assert!(unrelated("ざざああ", &k("じゃね")));
    }

    #[test]
    fn what_was_heard_in_a_mora_ignores_lengthening_and_a_trailing_n() {
        let kana = k("いぬ");
        // い (frames 1..4) then ぬ.
        let frames = [(1, 5), (5, 9)];
        let rivals = |heard: &[(char, usize)]| heard_rivals(&kana, heard, &frames);
        // Heard as written, with a long vowel or ん after: nothing to flag.
        assert!(rivals(&[('い', 1), ('い', 2), ('ぬ', 5), ('ー', 6), ('ん', 7)]).is_empty());
        // Another sound is a rival, named as heard.
        let found = rivals(&[('え', 1), ('ぬ', 5)]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].mora, 0);
        assert_eq!(found[0].kana, k("えぬ"));
        // The target heard inside noise is not made into a rival.
        assert!(rivals(&[('あ', 1), ('い', 2), ('ぬ', 5)]).is_empty());
        // A long garble in one mora is noise.
        assert!(rivals(&[('あ', 1), ('か', 2), ('さ', 3), ('た', 4), ('ぬ', 5)]).is_empty());
        // So is two moras, and a lone small kana.
        assert!(rivals(&[('ら', 1), ('い', 2), ('ぬ', 5)]).is_empty());
        assert!(rivals(&[('ょ', 1), ('ぬ', 5)]).is_empty());
    }

    #[test]
    fn a_rival_in_a_word_needs_another_vowel_and_sentences_have_none() {
        // The consonant alone (ぬ heard as む, び as み) is what the model does to right takes.
        let word = k("いぬ");
        let frames = [(1, 5), (5, 9)];
        assert!(heard_rivals(&word, &[('い', 1), ('む', 5)], &frames).is_empty());
        // A lone kana takes any sound.
        let one = k("ぬ");
        let found = heard_rivals(&one, &[('む', 1)], &[(1, 4)]);
        assert_eq!(found.len(), 1);
        // A long target (a sentence) gets no heard rival.
        let long = k("きょうはいいてんきですね");
        let frames: Vec<(usize, usize)> = (0..11).map(|i| (i * 4 + 1, i * 4 + 5)).collect();
        assert_eq!(moras(&long).len(), 11);
        assert!(heard_rivals(&long, &[('え', 1)], &frames).is_empty());
    }

    #[test]
    fn silence_is_heard_as_nothing() {
        let lp = speaking("");
        assert_eq!(lp.greedy(), "");
        assert_eq!(lp.frames(), 2);
    }

    #[test]
    fn faults_read_as_short_english() {
        assert_eq!(
            Fault::Sound("え".into()).describe("い"),
            "that sounded like 「え」, not 「い」"
        );
        assert_eq!(
            Fault::TooShort.describe("あ"),
            "hold 「あ」 longer, it's a long sound"
        );
    }

    #[test]
    fn a_weak_onset_and_a_held_vowel_is_not_a_bare_vowel_but_a_bare_vowel_is() {
        // が said with a quick onset and the vowel held: not an あ.
        let held = speaking_timed(&[('が', 1), ('あ', 8)]);
        let result = check(&held, &k("が"));
        assert!(result.passed(5.0), "{result:?}");
        // A true bare あ for が is still flagged, as it was.
        let bare = check(&speaking("あ"), &k("が"));
        assert!(!bare.passed(5.0), "{bare:?}");
        assert_eq!(
            bare.worst(5.0).map(|w| w.1),
            Some(&Fault::Sound("あ".into()))
        );
        // The same holds for a plain onset: し then a held い.
        assert!(check(&speaking_timed(&[('し', 1), ('い', 8)]), &k("し")).passed(5.0));
    }

    #[test]
    fn rivals_list_every_wrong_sound_and_tuned_picks_by_adjusted_gain() {
        use crate::score::Tuning;
        // 「が」 said as a bare あ: あ is far ahead, and other rivals are listed too.
        let check = check(&speaking("あ"), &k("が"));
        assert_eq!(check.target, "が");
        let gain_of = |said: &str| {
            check
                .rivals
                .iter()
                .find(|r| r.1 == said)
                .map(|r| r.2)
                .unwrap_or_else(|| panic!("{said} is not a rival: {:?}", check.rivals))
        };
        assert!(gain_of("あ") > 10.0 && check.rivals.iter().all(|r| r.0 == 0));
        assert!(check.rivals.len() > 5, "every neighbour is tried");
        // An empty tuning changes nothing, and the pair is known for the log.
        let same = check.tuned(&Tuning::default(), 5.0);
        assert_eq!(same.moras, check.moras);
        assert_eq!(same.picked.as_ref().map(|p| p.extra), Some(0.0));
        // The raw gain is far above the largest extra (10): still flagged.
        let mut tuning = Tuning::default();
        for g in [14.0, 15.0, 16.0] {
            tuning.add_own("が", "あ", g);
        }
        for g in [40.0, 41.0] {
            tuning.add_rival_side("が", "あ", g);
        }
        let mut strong = check.clone();
        for r in &mut strong.rivals {
            if r.1 == "あ" {
                r.2 = 30.0;
            }
        }
        strong.moras[0].0 = 30.0;
        let eased = strong.tuned(&tuning, 5.0);
        let picked = eased.picked.clone().unwrap();
        assert_eq!((picked.pair.as_str(), picked.extra), ("が>あ", 10.0));
        assert!((eased.moras[0].0 - 20.0).abs() < 1e-9);
        assert!(!eased.passed(5.0), "{eased:?}");
        // The synthetic 12 is within reach of the extra: the take passes.
        assert!(check.tuned(&tuning, 5.0).passed(5.0));
        // A borderline take goes the other way: あ is within the extra, so the next best rival
        // (or none) decides.
        let mut close = check.clone();
        close.rivals = vec![(0, "あ".into(), 12.0), (0, "ざ".into(), 6.0)];
        close.moras = vec![(12.0, Some(Fault::Sound("あ".into())))];
        let t = close.tuned(&tuning, 5.0);
        assert_eq!(t.moras[0], (6.0, Some(Fault::Sound("ざ".into()))));
        // が>ざ has nothing in the tuning: it is not eased by が>あ.
        assert_eq!(t.picked.unwrap().extra, 0.0);
        // Longer targets and other kinds of fault are never touched.
        let word = check_of_word();
        assert_eq!(word.tuned(&tuning, 5.0), word);
    }

    #[test]
    fn only_rivals_the_variants_list_have_a_known_gain_on_every_take() {
        assert!(lists("み", "び") && lists("と", "ど") && lists("が", "あ"));
        // Katakana are read as the kana they are.
        assert!(lists("ミ", "ビ"));
        // つ heard as じゅ or きゅ is only ever a heard rival.
        assert!(!lists("つ", "じゅ") && !lists("つ", "きゅ"));
    }

    #[test]
    fn a_take_is_flagged_just_past_the_placed_threshold() {
        use crate::score::Tuning;
        let mut tuning = Tuning::default();
        for (own, side) in [(12.0, 30.0), (14.0, 33.0), (17.0, 38.0)] {
            tuning.add_own("が", "あ", own);
            tuning.add_rival_side("が", "あ", side);
        }
        // The extra is 18.5: a rival 23 ahead passes, 24 ahead does not.
        let at = |gain: f64| {
            let mut result = check(&speaking("あ"), &k("が"));
            result.rivals = vec![(0, "あ".into(), gain)];
            result.moras = vec![(gain, Some(Fault::Sound("あ".into())))];
            result.tuned(&tuning, 5.0).passed(5.0)
        };
        assert!(at(23.0) && !at(24.0));
    }

    #[test]
    fn tuned_says_whether_the_pair_is_mixed() {
        use crate::score::Tuning;
        let mut result = check(&speaking("ま"), &k("も"));
        result.rivals = vec![(0, "ま".into(), 30.0)];
        result.moras = vec![(30.0, Some(Fault::Sound("ま".into())))];
        let plain = result.tuned(&Tuning::default(), 5.0);
        assert_eq!(plain.picked.as_ref().map(|p| p.mixed), Some(false));
        // The learner's careful も sits at 17-19 from ま, and their ま at 40-50: overlapping
        // enough to be taught.
        let mut tuning = Tuning::default();
        for (own, side) in [(17.0, 40.0), (18.0, 45.0), (19.0, 50.0)] {
            tuning.add_own("も", "ま", own);
            tuning.add_rival_side("も", "ま", side);
        }
        let mixed = result.tuned(&tuning, 5.0);
        let picked = mixed.picked.unwrap();
        assert_eq!((picked.extra, picked.mixed), (12.0, true));
        // The same pair on a clearly separable voice is eased and not mixed.
        let mut apart = Tuning::default();
        for (own, side) in [(8.0, 20.0), (10.0, 24.0), (11.0, 26.0)] {
            apart.add_own("も", "ま", own);
            apart.add_rival_side("も", "ま", side);
        }
        assert_eq!(
            result.tuned(&apart, 5.0).picked.map(|p| p.mixed),
            Some(false)
        );
    }

    fn check_of_word() -> Check {
        check(&speaking("こんにちは"), &k("こんにちは"))
    }

    #[test]
    fn a_pair_is_scored_in_hiragana_so_katakana_drills_share_it() {
        use crate::score::Tuning;
        let mut tuning = Tuning::default();
        tuning.dispute("が>あ");
        let hira = check(&speaking("あ"), &k("が")).tuned(&tuning, 5.0);
        let kata = check(&speaking("あ"), &k("ガ")).tuned(&tuning, 5.0);
        assert_eq!(hira.picked, kata.picked);
    }

    #[test]
    fn a_held_lone_ha_or_he_is_not_read_as_wa_or_e_and_a_yoon_split_survives_tuning() {
        use crate::score::Tuning;
        // A lone は or へ is judged as it always was: no held forms for it or for its rivals, so
        // the particle わ is not made a rival by the held form わあ (which accepts は).
        let held = check(&speaking_timed(&[('は', 1), ('あ', 8)]), &k("は"));
        let ワ = held.rivals.iter().find(|r| r.1 == "わ").map(|r| r.2);
        assert_eq!(ワ, Some(0.0), "{held:?}");
        for target in ["は", "へ"] {
            assert!(check(&speaking(target), &k(target)).passed(5.0), "{target}");
        }
        // Still flagged: は said as わ (not the particle), へ said as え.
        assert!(!check(&speaking("わ"), &k("は")).passed(5.0));
        assert!(!check(&speaking("え"), &k("へ")).passed(5.0));
        // A yoon said as two sounds (きよ) is a Split. When an eased Sound rival was on top, the
        // Split must come back as the fault instead of being lost.
        let mut result = check(&speaking("きよ"), &k("きょ"));
        result.rivals = vec![(0, "き".into(), 9.0)];
        result.faults = vec![(0, Fault::Split("きよ".into()), 7.0)];
        result.moras = vec![(9.0, Some(Fault::Sound("き".into())))];
        let mut tuning = Tuning::default();
        for g in [10.0, 10.0, 10.0] {
            tuning.add_own("きょ", "き", g);
        }
        tuning.add_rival_side("きょ", "き", 40.0);
        tuning.add_rival_side("きょ", "き", 40.0);
        let tuned = result.tuned(&tuning, 5.0);
        assert_eq!(tuned.moras[0], (7.0, Some(Fault::Split("きよ".into()))));
    }
}
