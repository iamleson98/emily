//! Shaping model text for speech: incremental sentence chunking and markdown stripping.
//!
//! [`SentenceChunker`] turns streamed deltas into sentence-sized pieces as soon as they are
//! complete so TTS can start on the first sentence while the model is still writing the second.
//! [`sanitize_for_speech`] then removes markup from each piece.

use std::sync::LazyLock;

use regex::Regex;

/// Sentences longer than this (in characters) are force-split, preferably at the last clause
/// break, otherwise on a space. Kept high because every split costs an audible pause.
const MAX_CHUNK_CHARS: usize = 300;
/// A forced split prefers a clause break only if it lies at least this far into the chunk, so a
/// comma near the start does not leave a long tail.
const FORCE_CLAUSE_MIN_CHARS: usize = 100;
/// Text with no whitespace at all (e.g. unpunctuated CJK) is hard-split beyond this length.
const HARD_SPLIT_CHARS: usize = 400;
/// The first chunk may end at a clause break (`, ; :` or a dash, followed by a space) once it has
/// this many characters: the sooner speech starts the better, and the next chunk is synthesised
/// while this one plays. Earlier breaks ("Well, ...") sound like a sentence end, so the chunk
/// must also hold at least two words. The second chunk has its own, later threshold; the rest
/// end only at sentences.
///
/// What a chunk costs, measured on 1,236 first sentences in the real log (Kokoro and VOICEVOX
/// on the user's Mac, median): about 265 ms fixed plus 19 ms per character (5 characters 330 ms,
/// 30 characters 730 ms, 60 characters 1.2 s, 100 characters 2.6 s), 2-3 times what this file
/// first assumed. Speech plays at about 70 ms per character, so the chunk that follows stays
/// ahead of playback while it is no more than about `(70 * first - 265) / 19` characters
/// (60 after a 20-character first chunk, 45 after a 16-character one).
const FIRST_CLAUSE_MIN_CHARS: usize = 16;
/// The second chunk, when its sentence runs on, is cut at the first clause break from this many
/// characters in, so synthesis stays ahead of playback instead of waiting for a long sentence
/// to end (see [`FIRST_CLAUSE_MIN_CHARS`] for how long it may be). Sentences shorter than this
/// end at their full stop as before.
const SECOND_CLAUSE_MIN_CHARS: usize = 44;
/// Where the soft cut may fall at the earliest (it has no punctuation to lean on).
const FIRST_SOFT_CUT_MIN_CHARS: usize = 28;
/// Same for CJK clause marks (`，；：、`), where a character carries much more speech.
const FIRST_CJK_CLAUSE_MIN_CHARS: usize = 30;
/// Fallback: if the first chunk has no sentence or clause boundary by this many characters, cut
/// it at a word boundary (at least [`FIRST_SOFT_CUT_MIN_CHARS`] in) so speech does start. By the
/// measured cost, 56 characters take about 1.3 s before the first sound where the 90 this was
/// once set to take about 2 s; the cut chunk plays for about 3.9 s, which hides the next one.
const FIRST_SOFT_CUT_CHARS: usize = 56;
/// The modelled cost of synthesising a chunk of `n` characters: [`SYNTH_FIXED_MS`] plus
/// [`SYNTH_MS_PER_CHAR`] per character (see [`FIRST_CLAUSE_MIN_CHARS`] for where it comes from),
/// and the modelled playing time of `n` characters, [`PLAY_MS_PER_CHAR`] each.
const SYNTH_FIXED_MS: usize = 265;
const SYNTH_MS_PER_CHAR: usize = 19;
const PLAY_MS_PER_CHAR: usize = 70;
/// How long a chunk may take to synthesise beyond what the chunk before it plays for, before it
/// is cut shorter: a gap this small is not heard as one.
const ALLOWED_GAP_MS: usize = 150;
/// A chunk after the first is never soft-cut shorter than this, whatever the model says (after
/// a very short chunk a gap is unavoidable, and tiny chunks only add breaks).
const MIN_FOLLOW_CHARS: usize = 60;

/// The most characters a chunk may have when it follows a chunk of `prev_chars`, so that it is
/// synthesised (while the previous one plays) within [`ALLOWED_GAP_MS`] of that one ending. A
/// long sentence with no punctuation is cut at this length instead of making the listener wait.
fn follow_limit(prev_chars: usize) -> usize {
    ((PLAY_MS_PER_CHAR * prev_chars + ALLOWED_GAP_MS).saturating_sub(SYNTH_FIXED_MS)
        / SYNTH_MS_PER_CHAR)
        .max(MIN_FOLLOW_CHARS)
}

/// Words a soft cut prefers to fall in front of: a phrase boundary, so the cut sounds like a
/// breath and not like a word chopped out of a phrase.
const SOFT_CUT_BEFORE: &[&str] = &[
    "and", "but", "or", "so", "because", "which", "that", "while", "when", "if", "with", "then",
];

/// Words whose trailing period does not end a sentence.
const ABBREVIATIONS: &[&str] = &[
    "mr", "mrs", "ms", "mx", "dr", "prof", "sr", "jr", "st", "mt", "vs", "etc", "inc", "ltd", "co",
    "corp", "approx", "dept", "est", "fig", "gen", "gov", "hon", "lt", "col", "sgt", "rev", "ave",
    "blvd", "jan", "feb", "mar", "apr", "jun", "jul", "aug", "sep", "sept", "oct", "nov", "dec",
];

/// A piece of the filtered stream.
enum Seg {
    /// Ordinary (non-code) text.
    Text(String),
    /// A fenced code block started or ended: flush pending text so it is not glued to what follows.
    Break,
}

/// Incrementally splits streamed text into speakable chunks.
///
/// Chunks end at sentence boundaries and at line breaks. The first chunk may instead end at a
/// clause break (`,` `;` `:` or a dash followed by a space) once it is at least 16 characters
/// and two words long, for a faster first audio without an unnatural mid-phrase cut; the second
/// chunk does the same from 44 characters on. Numbers (`3.14`, `1,000`), common abbreviations
/// (`e.g.`, `Mr.`, `U.S.`),
/// list markers (`1.`), ellipses and URLs never end a chunk. Fenced code blocks are dropped, even
/// when the fence is split across deltas. A sentence that runs past about 300 characters is
/// split at its last clause break, or on a space if it has none. The first chunk, which has no
/// earlier audio to hide behind, is cut on a word boundary at 56 characters instead.
///
/// Chunks are returned as written (markdown included); run them through
/// [`sanitize_for_speech`] before synthesis.
#[derive(Debug)]
pub struct SentenceChunker {
    buf: String,
    held: String,
    in_code: bool,
    /// Chunks emitted so far (the first two may be cut at clause breaks).
    emitted: usize,
    /// Length in characters of the chunk emitted last: how long it plays decides how long the
    /// next one may be before synthesising it makes a gap (see [`follow_limit`]).
    prev_chars: usize,
}

impl Default for SentenceChunker {
    fn default() -> Self {
        Self::new()
    }
}

impl SentenceChunker {
    /// A fresh chunker.
    pub fn new() -> Self {
        Self {
            buf: String::new(),
            held: String::new(),
            in_code: false,
            emitted: 0,
            prev_chars: 0,
        }
    }

    /// Feed a streamed delta; returns the chunks completed by it (possibly none).
    pub fn push(&mut self, delta: &str) -> Vec<String> {
        let mut out = Vec::new();
        for seg in self.filter_code(delta) {
            match seg {
                Seg::Text(t) => {
                    self.buf.push_str(&t);
                    self.drain(&mut out);
                }
                Seg::Break => {
                    let rest = std::mem::take(&mut self.buf);
                    self.emit(&rest, &mut out);
                }
            }
        }
        out
    }

    /// Flush whatever remains and reset for reuse.
    pub fn finish(&mut self) -> Option<String> {
        if !self.in_code {
            let held = std::mem::take(&mut self.held);
            self.buf.push_str(&held);
        }
        let rest = std::mem::take(&mut self.buf);
        *self = Self::new();
        let rest = rest.trim();
        has_content(rest).then(|| rest.to_owned())
    }

    fn emit(&mut self, text: &str, out: &mut Vec<String>) {
        let text = text.trim();
        if has_content(text) {
            out.push(text.to_owned());
            self.emitted += 1;
            self.prev_chars = text.chars().count();
        }
    }

    fn drain(&mut self, out: &mut Vec<String>) {
        loop {
            let start = self.buf.len() - self.buf.trim_start().len();
            self.buf.drain(..start);
            let Some(end) = find_boundary(&self.buf, self.emitted, self.prev_chars) else {
                return;
            };
            let chunk: String = self.buf.drain(..end).collect();
            self.emit(&chunk, out);
        }
    }

    /// Remove fenced code blocks from the stream, holding back a possible partial fence.
    fn filter_code(&mut self, delta: &str) -> Vec<Seg> {
        let mut input = std::mem::take(&mut self.held);
        input.push_str(delta);
        let mut segs = Vec::new();
        let mut rest = input.as_str();
        loop {
            match rest.find("```") {
                Some(p) => {
                    if !self.in_code && p > 0 {
                        segs.push(Seg::Text(rest[..p].to_owned()));
                    }
                    segs.push(Seg::Break);
                    self.in_code = !self.in_code;
                    rest = &rest[p + 3..];
                }
                None => {
                    let ticks = rest
                        .bytes()
                        .rev()
                        .take(2)
                        .take_while(|b| *b == b'`')
                        .count();
                    let (body, tail) = rest.split_at(rest.len() - ticks);
                    if !self.in_code && !body.is_empty() {
                        segs.push(Seg::Text(body.to_owned()));
                    }
                    self.held = tail.to_owned();
                    return segs;
                }
            }
        }
    }
}

fn has_content(s: &str) -> bool {
    s.chars().any(char::is_alphanumeric)
}

fn is_terminator(c: char) -> bool {
    matches!(
        c,
        '.' | '!' | '?' | '…' | '。' | '！' | '？' | '।' | '؟' | '‽'
    )
}

fn is_cjk_terminator(c: char) -> bool {
    matches!(c, '。' | '！' | '？')
}

fn is_closer(c: char) -> bool {
    matches!(
        c,
        '"' | '\'' | '”' | '’' | ')' | ']' | '}' | '»' | '*' | '_' | '`' | '~'
    )
}

/// Where to cut an unpunctuated first chunk, from the characters `window` (the part of `buf`
/// where a cut may fall): in front of the last conjunction or similar word that lies wholly in
/// the window, else at the last space. Returns the byte offset of that space.
fn soft_cut_point(buf: &str, window: &[(usize, char)]) -> Option<usize> {
    let end = window.last().map_or(0, |&(p, c)| p + c.len_utf8());
    let mut last_space = None;
    let mut last_phrase = None;
    for &(p, c) in window.iter().filter(|(_, c)| c.is_whitespace()) {
        last_space = Some(p);
        let word = buf[p + c.len_utf8()..end].split_whitespace().next();
        // A word touching the window's end may still be growing: only complete ones count.
        let complete = word.is_some_and(|w| p + c.len_utf8() + w.len() < end);
        if complete && word.is_some_and(|w| SOFT_CUT_BEFORE.contains(&w.to_lowercase().as_str())) {
            last_phrase = Some(p);
        }
    }
    last_phrase.or(last_space)
}

/// Find the end (byte offset, exclusive) of the first complete chunk in `buf`, if any.
/// `buf` has no leading whitespace.
fn find_boundary(buf: &str, emitted: usize, prev_chars: usize) -> Option<usize> {
    let first = emitted == 0;
    let second = emitted == 1;
    let chars: Vec<(usize, char)> = buf.char_indices().collect();
    let n = chars.len();
    let mut i = 0;
    // No boundary by the soft cut length and no usable space before it, so
    // cut at the next space instead. Decided from the text seen so far at each position, so the
    // result does not depend on how the stream was split into deltas.
    let mut soft_cut_pending = false;
    // Where a chunk with no boundary is cut: the first at a fixed length, each later one at the
    // longest length whose synthesis the previous chunk's playback still hides.
    // (A limit past the forced-split length changes nothing: that split, which prefers a
    // clause break, takes over.)
    let (soft_min, soft_at) = if first {
        (FIRST_SOFT_CUT_MIN_CHARS, FIRST_SOFT_CUT_CHARS)
    } else {
        let at = follow_limit(prev_chars);
        if at >= MAX_CHUNK_CHARS {
            (0, usize::MAX)
        } else {
            (at / 2, at)
        }
    };
    while i < n {
        let (pos, c) = chars[i];
        if c == '\n' {
            return Some(pos);
        }
        if i == soft_at {
            if let Some(p) = soft_cut_point(buf, &chars[soft_min..i]) {
                return Some(p);
            }
            soft_cut_pending = true;
        }
        if soft_cut_pending && c.is_whitespace() {
            return Some(pos);
        }
        if is_terminator(c) {
            let mut j = i;
            while j < n && is_terminator(chars[j].1) {
                j += 1;
            }
            let run: Vec<char> = chars[i..j].iter().map(|(_, c)| *c).collect();
            let mut k = j;
            while k < n && is_closer(chars[k].1) {
                k += 1;
            }
            if run.iter().all(|c| is_cjk_terminator(*c)) || is_cjk_terminator(chars[j - 1].1) {
                return Some(chars.get(k).map_or(buf.len(), |(p, _)| *p));
            }
            let Some(&(next_pos, next)) = chars.get(k) else {
                return force_split(buf, &chars);
            };
            if !next.is_whitespace() {
                // "3.14", "file.txt", "?a=1": the terminator is inside a token.
                i = k;
                continue;
            }
            let is_strong = run.iter().any(|c| matches!(c, '!' | '?' | '‽' | '؟'));
            let is_ellipsis = !is_strong && (run.len() >= 2 || run[0] == '…');
            if is_strong {
                return Some(next_pos);
            }
            if is_ellipsis {
                // Only an ellipsis followed by a capital starts a new sentence.
                let mut m = k;
                while m < n && chars[m].1.is_whitespace() {
                    m += 1;
                }
                match chars.get(m) {
                    None => return force_split(buf, &chars),
                    Some((_, nc)) if nc.is_uppercase() => return Some(next_pos),
                    Some(_) => {
                        i = m;
                        continue;
                    }
                }
            }
            if run[0] == '.' && !period_ends_sentence(&buf[..pos]) {
                i = k;
                continue;
            }
            return Some(next_pos);
        }
        if first || second {
            let min = if first {
                FIRST_CLAUSE_MIN_CHARS
            } else {
                SECOND_CLAUSE_MIN_CHARS
            };
            if i + 1 >= min
                && is_clause_mark(&chars, i)
                && chars[..i].iter().any(|(_, c)| c.is_whitespace())
            {
                match chars.get(i + 1) {
                    None => return force_split(buf, &chars),
                    Some((p, nc)) if nc.is_whitespace() => return Some(*p),
                    Some(_) => {}
                }
            }
            if first
                && i + 1 >= FIRST_CJK_CLAUSE_MIN_CHARS
                && matches!(c, '，' | '；' | '：' | '、')
            {
                return Some(pos + c.len_utf8());
            }
        }
        i += 1;
    }
    force_split(buf, &chars)
}

/// Whether `chars[i]` is a clause mark (`, ; :`, or a dash such as ` - `, `–`, `—`). The caller
/// checks that whitespace follows. A hyphen counts only when it stands alone between spaces.
fn is_clause_mark(chars: &[(usize, char)], i: usize) -> bool {
    match chars[i].1 {
        ',' | ';' | ':' | '–' | '—' => true,
        '-' => i > 0 && chars[i - 1].1.is_whitespace(),
        _ => false,
    }
}

/// Split an over-long run: at the last clause break within the limit (if far enough in), else on
/// the last space.
fn force_split(buf: &str, chars: &[(usize, char)]) -> Option<usize> {
    let n = chars.len();
    if n <= MAX_CHUNK_CHARS {
        return None;
    }
    // Clause break at index i with whitespace at i + 1: split before that whitespace.
    if let Some(i) = (FORCE_CLAUSE_MIN_CHARS..MAX_CHUNK_CHARS - 1)
        .rev()
        .find(|&i| is_clause_mark(chars, i) && chars[i + 1].1.is_whitespace())
    {
        return Some(chars[i + 1].0);
    }
    if let Some(&(pos, _)) = chars[1..MAX_CHUNK_CHARS]
        .iter()
        .rev()
        .find(|(_, c)| c.is_whitespace())
    {
        return Some(pos);
    }
    (n > HARD_SPLIT_CHARS).then(|| chars.get(MAX_CHUNK_CHARS).map_or(buf.len(), |(p, _)| *p))
}

/// Whether the `.` that directly follows `before` ends a sentence (as opposed to ending an
/// abbreviation, an initial or a list number).
fn period_ends_sentence(before: &str) -> bool {
    let raw = before.rsplit(char::is_whitespace).next().unwrap_or("");
    let word = raw.trim_start_matches(['(', '[', '"', '\'', '“', '‘', '*', '_']);
    if word.is_empty() {
        return true;
    }
    // "1." / "a." at the very start of a chunk is a list marker.
    let at_start = before[..before.len() - raw.len()].trim().is_empty();
    let single_alpha = word.chars().count() == 1 && word.chars().all(char::is_alphabetic);
    if at_start && (single_alpha || (word.len() <= 3 && word.bytes().all(|b| b.is_ascii_digit()))) {
        return false;
    }
    let lower = word.to_lowercase();
    if ABBREVIATIONS.contains(&lower.as_str()) {
        return false;
    }
    // Dotted initialisms: "U.S", "e.g", "p.m".
    let segments: Vec<&str> = word.split('.').collect();
    if segments.len() >= 2
        && segments
            .iter()
            .all(|s| s.chars().count() == 1 && s.chars().all(char::is_alphabetic))
    {
        return false;
    }
    // A lone capital initial ("J. Smith") but not the words "I" or "A".
    if single_alpha && word.chars().all(char::is_uppercase) && word != "I" && word != "A" {
        return false;
    }
    true
}

// ---------------------------------------------------------------------------------------------
// Markdown stripping
// ---------------------------------------------------------------------------------------------

#[allow(clippy::expect_used)] // patterns are literals checked by the tests
fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid regex literal")
}

static FENCED: LazyLock<Regex> = LazyLock::new(|| re(r"(?s)```.*?```"));
static UNCLOSED_FENCE: LazyLock<Regex> = LazyLock::new(|| re(r"(?s)```.*$"));
/// Model special-token markup such as `<｜DSML｜…>` or `<｜end▁of▁sentence｜>`; an unclosed DSML
/// start swallows the rest.
static SPECIAL_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?s)</?\s*[｜|]+\s*DSML[^<>]*>|</?\s*[｜|][^<>｜|]*[｜|][^<>]*>"));
static DSML_TAIL: LazyLock<Regex> = LazyLock::new(|| re(r"(?s)<\s*[｜|]+\s*DSML.*$"));
/// Bracketed notes the model may copy from the history (`[interrupted]`, `[The user cut off
/// your last reply; …]`): never words to say.
static HISTORY_NOTE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)\[\s*(?:interrupted|the user cut off[^\]]*)\s*\]"));
static IMAGE: LazyLock<Regex> = LazyLock::new(|| re(r"!\[([^\]]*)\]\([^)]*\)"));
static LINK: LazyLock<Regex> = LazyLock::new(|| re(r"\[([^\]]+)\]\([^)]*\)"));
static REF_LINK: LazyLock<Regex> = LazyLock::new(|| re(r"\[([^\]]+)\]\[[^\]]*\]"));
static AUTOLINK: LazyLock<Regex> = LazyLock::new(|| re(r"<(?:https?://|www\.)[^>\s]+>"));
static URL: LazyLock<Regex> = LazyLock::new(|| re(r#"(?:https?://|www\.)[^\s<>"'`]+"#));
static HTML_TAG: LazyLock<Regex> = LazyLock::new(|| re(r"</?[A-Za-z][^>]*>"));
static INLINE_CODE: LazyLock<Regex> = LazyLock::new(|| re(r"`([^`]*)`"));
static BOLD: LazyLock<Regex> = LazyLock::new(|| re(r"\*\*([^*]+)\*\*"));
static ITALIC: LazyLock<Regex> = LazyLock::new(|| re(r"\*([^*\s][^*]*)\*"));
static STRIKE: LazyLock<Regex> = LazyLock::new(|| re(r"~~([^~]+)~~"));
static UNDERSCORE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(^|[^\w])_{1,2}([^_\s](?:[^_]*[^_\s])?)_{1,2}($|[^\w])"));
static HEADER: LazyLock<Regex> = LazyLock::new(|| re(r"^\s{0,3}#{1,6}\s+"));
static QUOTE: LazyLock<Regex> = LazyLock::new(|| re(r"^\s*>+\s?"));
static BULLET: LazyLock<Regex> = LazyLock::new(|| re(r"^\s*[-*+•]\s+(?:\[[ xX]\]\s+)?"));
static NUMBERED: LazyLock<Regex> = LazyLock::new(|| re(r"^\s*\d{1,3}[.)]\s+"));

fn is_emoji_or_joiner(c: char) -> bool {
    matches!(c as u32,
        0x1F000..=0x1FAFF | 0x2600..=0x27BF | 0x2B00..=0x2BFF | 0xFE00..=0xFE0F | 0x200D | 0x20E3)
}

fn is_rule_line(line: &str) -> bool {
    let t = line.trim();
    let marks = t.chars().filter(|c| !c.is_whitespace()).count();
    marks >= 3 && t.chars().all(|c| matches!(c, '-' | '*' | '_' | '=' | ' '))
}

/// Turn a markdown table row into comma-separated cells; separator rows become empty.
fn table_row(line: &str) -> String {
    let t = line.trim();
    if t.chars().all(|c| matches!(c, '|' | '-' | ':' | ' ')) {
        return String::new();
    }
    t.split('|')
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

fn strip_inline(line: &str) -> String {
    let mut s = IMAGE.replace_all(line, "$1").into_owned();
    s = LINK.replace_all(&s, "$1").into_owned();
    s = REF_LINK.replace_all(&s, "$1").into_owned();
    s = AUTOLINK.replace_all(&s, "a link").into_owned();
    s = URL
        .replace_all(&s, |caps: &regex::Captures<'_>| {
            let m = &caps[0];
            let trimmed = m.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '}']);
            format!("a link{}", &m[trimmed.len()..])
        })
        .into_owned();
    s = HTML_TAG.replace_all(&s, "").into_owned();
    s = INLINE_CODE.replace_all(&s, "$1").into_owned();
    s = BOLD.replace_all(&s, "$1").into_owned();
    s = ITALIC.replace_all(&s, "$1").into_owned();
    s = STRIKE.replace_all(&s, "$1").into_owned();
    for _ in 0..3 {
        let next = UNDERSCORE.replace_all(&s, "$1$2$3").into_owned();
        if next == s {
            break;
        }
        s = next;
    }
    s.retain(|c| !matches!(c, '*' | '`' | '~') && !is_emoji_or_joiner(c));
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Text for the code-built confirmation question: whitespace is normalised and *nothing else*
/// is changed. The markdown sanitiser would drop `<...>` as an HTML tag, turn URLs into "a
/// link" and remove code fences, which is how a staged command could be shown and spoken as
/// something else than what runs. (Descriptions are made speech-safe, once, when staged.)
pub fn verbatim_for_speech(text: &str) -> String {
    let spoken = text.split(SCREEN_ONLY).next().unwrap_or("");
    spoken.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Marks the rest of a code-written question as for the screen only: it is shown, kept in the
/// history, and not spoken (a command is read on screen, not aloud). U+2063, invisible.
pub const SCREEN_ONLY: char = '\u{2063}';

/// Strip markdown for speech: headers, emphasis, bullets and numbering, links (to their text),
/// inline code (to its content), tables, fenced code (dropped), HTML tags and emoji; bare URLs
/// become "a link"; whitespace is collapsed. Returns an empty string if nothing speakable is left.
pub fn sanitize_for_speech(text: &str) -> String {
    let text = DSML_TAIL.replace_all(text, "");
    let text = SPECIAL_TOKEN.replace_all(&text, "");
    let text = HISTORY_NOTE.replace_all(&text, "");
    let text = FENCED.replace_all(
        &text,
        |caps: &regex::Captures<'_>| {
            if caps[0].contains('\n') { "\n" } else { " " }
        },
    );
    let text = UNCLOSED_FENCE.replace_all(&text, "");
    let mut lines: Vec<String> = Vec::new();
    for raw in text.lines() {
        if is_rule_line(raw) {
            continue;
        }
        let mut line = raw.to_owned();
        if raw.trim_start().starts_with('|') {
            line = table_row(raw);
        } else {
            for re in [&*HEADER, &*QUOTE, &*BULLET, &*NUMBERED] {
                line = re.replace(&line, "").into_owned();
            }
        }
        let line = strip_inline(&line);
        if has_content(&line) {
            lines.push(line);
        }
    }
    let last = lines.len().saturating_sub(1);
    let mut out = String::new();
    for (i, line) in lines.iter().enumerate() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(line);
        let ends_with_punct =
            line.ends_with(|c: char| is_terminator(c) || matches!(c, ':' | ';' | ',' | '，'));
        if i != last && !ends_with_punct {
            out.push('.');
        }
    }
    if has_content(&out) {
        out
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copied_history_note_is_never_spoken() {
        assert_eq!(sanitize_for_speech("Good job. [interrupted]"), "Good job.");
        assert_eq!(sanitize_for_speech("[Interrupted] Next one."), "Next one.");
        assert_eq!(sanitize_for_speech("[interrupted]"), "");
        assert_eq!(
            sanitize_for_speech(
                "[The user cut off your last reply; they heard only the part shown] Sure."
            ),
            "Sure."
        );
        // Other brackets are left alone.
        assert_eq!(
            sanitize_for_speech("Say [a] then [b]."),
            "Say [a] then [b]."
        );
    }

    #[test]
    fn special_token_markup_is_never_spoken() {
        assert_eq!(
            sanitize_for_speech("Hello. <｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"x\">"),
            "Hello."
        );
        assert_eq!(
            sanitize_for_speech("Done <｜end▁of▁sentence｜> now"),
            "Done now"
        );
        assert_eq!(
            sanitize_for_speech("a </｜DSML｜function_calls> b <|im_end|>"),
            "a b"
        );
        assert_eq!(sanitize_for_speech("1 < 2 and 3 > 2"), "1 < 2 and 3 > 2");
        assert_eq!(sanitize_for_speech("<｜｜DSML｜｜ calls>"), "");
    }

    /// Push `deltas`, then finish; return all chunks in order.
    fn chunks(deltas: &[&str]) -> Vec<String> {
        let mut c = SentenceChunker::new();
        let mut out: Vec<String> = deltas.iter().flat_map(|d| c.push(d)).collect();
        out.extend(c.finish());
        out
    }

    /// A chunker that has just emitted a chunk of `chars` characters (not the first).
    fn after_chunk(chars: usize) -> SentenceChunker {
        let mut c = SentenceChunker::new();
        c.emitted = 2;
        c.prev_chars = chars;
        c
    }

    /// Split `text` into 1-3 char deltas to simulate token streaming.
    fn char_stream(text: &str, size: usize) -> Vec<String> {
        let chars: Vec<char> = text.chars().collect();
        chars.chunks(size).map(|c| c.iter().collect()).collect()
    }

    fn chunks_streamed(text: &str, size: usize) -> Vec<String> {
        let deltas = char_stream(text, size);
        let refs: Vec<&str> = deltas.iter().map(String::as_str).collect();
        chunks(&refs)
    }

    #[test]
    fn basic_sentences() {
        assert_eq!(
            chunks(&["Hello there. How are you? I am fine!"]),
            ["Hello there.", "How are you?", "I am fine!"]
        );
    }

    #[test]
    fn first_chunk_is_cut_at_a_word_boundary_when_unpunctuated() {
        let text = "well this is a fairly long opening without any punctuation at all so we keep going and going and going and going and going and going and going and going and going until the very end of it.";
        let out = chunks(&[text]);
        assert!(out.len() >= 2, "{out:?}");
        let first = &out[0];
        assert!((28..=56).contains(&first.chars().count()), "{first:?}");
        assert!(text.starts_with(first.as_str()));
        // Only the first chunk is cut early: the rest waits for the sentence end.
        assert_eq!(out[1], text[first.len()..].trim());
        for size in 1..=9 {
            assert_eq!(chunks_streamed(text, size), out, "delta size {size}");
        }
    }

    #[test]
    fn soft_cut_prefers_to_fall_before_a_conjunction() {
        let text = "I think that is a really good idea and I would start with the smaller project first because it gives you a quick win.";
        let out = chunks(&[text]);
        assert_eq!(out[0], "I think that is a really good idea");
        for size in 1..=9 {
            assert_eq!(chunks_streamed(text, size), out, "delta size {size}");
        }
    }

    #[test]
    fn soft_cut_never_splits_numbers_or_urls() {
        let text = "we looked at https://example.com/a/very/long/path/that/keeps/going/and/going/forever/and/on/and/on/and/on/and/on/and/on/and/on/and/on/and/on/and/on/and/on/and/on 3.14159265358979 more";
        let out = chunks(&[text]);
        assert_eq!(out.join(" "), text);
        for c in &out {
            assert!(!c.ends_with("https://example.com/a/very"), "{c:?}");
        }
        // No whitespace inside the first 56 chars after position 28: wait for the next space.
        let long_token = format!("{} tail words follow here.", "x".repeat(100));
        let out = chunks(&[&long_token]);
        assert_eq!(out[0], "x".repeat(100));
    }

    #[test]
    fn short_or_punctuated_first_chunks_are_unaffected() {
        assert_eq!(chunks(&["Short opening here"]), ["Short opening here"]);
        assert_eq!(
            chunks(&[
                "Hello there, my friend. And then a much longer second sentence that has no clause break in it at all."
            ]),
            [
                "Hello there, my friend.",
                "And then a much longer second sentence that has no clause break in it at all."
            ]
        );
    }

    #[test]
    fn same_result_regardless_of_delta_size() {
        let text = "It is 3.14 today. The U.S. team won, e.g. in Paris! Want more? Yes... Okay.";
        let expected = chunks(&[text]);
        for size in 1..=7 {
            assert_eq!(chunks_streamed(text, size), expected, "delta size {size}");
        }
    }

    #[test]
    fn emits_as_soon_as_boundary_is_known() {
        let mut c = SentenceChunker::new();
        assert!(
            c.push("Hello there.").is_empty(),
            "needs lookahead past the period"
        );
        assert_eq!(c.push(" How"), ["Hello there."]);
        assert!(c.push(" are you").is_empty());
        assert_eq!(c.finish().as_deref(), Some("How are you"));
        assert_eq!(c.finish(), None);
    }

    #[test]
    fn decimals_and_thousands() {
        assert_eq!(
            chunks(&["Pi is about 3.14 and the pool holds 1,000 liters. Nice."]),
            ["Pi is about 3.14 and the pool holds 1,000 liters.", "Nice."]
        );
        assert_eq!(
            chunks(&["It costs $2.50 today."]),
            ["It costs $2.50 today."]
        );
        assert_eq!(
            chunks(&["Up 2.4% since 10:30. Good."]),
            ["Up 2.4% since 10:30.", "Good."]
        );
    }

    #[test]
    fn abbreviations_do_not_split() {
        assert_eq!(
            chunks(&["Use fruit, e.g. apples. Done."]),
            ["Use fruit, e.g. apples.", "Done."]
        );
        assert_eq!(
            chunks(&["Ask Mr. Smith about it. Okay."]),
            ["Ask Mr. Smith about it.", "Okay."]
        );
        assert_eq!(
            chunks(&["Dr. Lee met Mrs. Tran at 5 p.m. today. Fine."]),
            ["Dr. Lee met Mrs. Tran at 5 p.m. today.", "Fine."]
        );
        assert_eq!(
            chunks(&["He moved to the U.S. last year. Cool."]),
            ["He moved to the U.S. last year.", "Cool."]
        );
        assert_eq!(
            chunks(&["That is i.e. a test. Yes."]),
            ["That is i.e. a test.", "Yes."]
        );
        assert_eq!(
            chunks(&["Ask J. Smith. Then go."]),
            ["Ask J. Smith.", "Then go."]
        );
        // "I." and "A." are real words.
        assert_eq!(
            chunks(&["So do I. Then we go."]),
            ["So do I.", "Then we go."]
        );
    }

    #[test]
    fn ellipsis_and_interrobang() {
        assert_eq!(
            chunks(&["Well... let me think. Okay."]),
            ["Well... let me think.", "Okay."]
        );
        assert_eq!(
            chunks(&["I wonder… Maybe tomorrow."]),
            ["I wonder…", "Maybe tomorrow."]
        );
        assert_eq!(
            chunks(&["I don't know... Let me check."]),
            ["I don't know...", "Let me check."]
        );
        assert_eq!(
            chunks(&["Really?! Yes!! Wow."]),
            ["Really?!", "Yes!!", "Wow."]
        );
        assert_eq!(chunks(&["Is it?! No"]), ["Is it?!", "No"]);
        assert_eq!(
            chunks(&["He said \"Stop!\" Then left."]),
            ["He said \"Stop!\"", "Then left."]
        );
    }

    #[test]
    fn urls_are_not_split() {
        assert_eq!(
            chunks(&["See https://example.com/a.b?x=1&y=2 now. Bye."]),
            ["See https://example.com/a.b?x=1&y=2 now.", "Bye."]
        );
        assert_eq!(
            chunks(&["Visit www.example.com or example.org/path."]),
            ["Visit www.example.com or example.org/path."]
        );
        assert_eq!(
            chunks(&["Open file.txt then run main.rs. Done."]),
            ["Open file.txt then run main.rs.", "Done."]
        );
    }

    #[test]
    fn numbered_lists_and_bullets() {
        assert_eq!(
            chunks(&["1. First item\n2. Second item\n10. Tenth item\n"]),
            ["1. First item", "2. Second item", "10. Tenth item"]
        );
        assert_eq!(
            chunks(&["- apples\n- pears\n* plums\n"]),
            ["- apples", "- pears", "* plums"]
        );
        assert_eq!(
            chunks(&["# Title\nBody text here."]),
            ["# Title", "Body text here."]
        );
        assert_eq!(chunks(&["a. Alpha\nb. Beta"]), ["a. Alpha", "b. Beta"]);
        // list markers also survive char-by-char streaming
        assert_eq!(
            chunks_streamed("1. First item\n2. Second item\n", 1),
            ["1. First item", "2. Second item"]
        );
    }

    #[test]
    fn fenced_code_is_skipped() {
        assert_eq!(
            chunks(&["Here is code.\n```python\nprint('hi. there')\n```\nThat is all."]),
            ["Here is code.", "That is all."]
        );
        // Unterminated fence: everything after is dropped.
        assert_eq!(chunks(&["Before.\n```\nx = 1.\ny = 2."]), ["Before."]);
    }

    #[test]
    fn fence_split_across_deltas() {
        assert_eq!(
            chunks(&[
                "Look: ",
                "``",
                "`rust\nfn main() {}\n",
                "``",
                "` Done",
                " now."
            ]),
            ["Look:", "Done now."]
        );
        for size in 1..=5 {
            assert_eq!(
                chunks_streamed("Intro text.\n```js\nlet a = 1.5;\n```\nOutro.", size),
                ["Intro text.", "Outro."],
                "size {size}"
            );
        }
        assert_eq!(
            chunks(&["Run ", "`", "ls", "`", " now."]),
            ["Run `ls` now."]
        );
    }

    #[test]
    fn first_clause_early_flush() {
        let mut c = SentenceChunker::new();
        let out = c.push("Well, the weather in Hanoi today is quite mild, with sun and clouds. ");
        assert_eq!(out[0], "Well, the weather in Hanoi today is quite mild,");
        assert_eq!(out[1], "with sun and clouds.");
        // Only the first chunk is eligible.
        let out = c.push("Tomorrow will be warm and dry, and mild by evening, then cool. ");
        assert_eq!(
            out,
            ["Tomorrow will be warm and dry, and mild by evening, then cool."]
        );
    }

    #[test]
    fn early_flush_needs_32_chars_and_following_space() {
        assert_eq!(
            chunks(&["Yes, of course. Sure."]),
            ["Yes, of course.", "Sure."]
        );
        // 32+ chars but the colon is in a time, not followed by a space.
        assert_eq!(
            chunks(&["The team meeting is at exactly 12:30 tomorrow. Ok."]),
            ["The team meeting is at exactly 12:30 tomorrow.", "Ok."]
        );
        let lead = "The things you need to know before the trip are";
        let mut c = SentenceChunker::new();
        assert!(
            c.push(&format!("{lead} these:")).is_empty(),
            "waits for the space"
        );
        assert_eq!(c.push(" first"), [format!("{lead} these:")]);
    }

    #[test]
    fn short_first_clause_does_not_split() {
        // Under 16 chars a comma, semicolon, colon or dash is not a break.
        let text = "Well, it is; clear skies. Ok.";
        assert_eq!(chunks(&[text]), ["Well, it is; clear skies.", "Ok."]);
        let text = "Hi, so; ok: go";
        assert_eq!(chunks(&[text]), ["Hi, so; ok: go"]);
        // A single long word before the mark is not a chunk of its own.
        let text = "Unfortunately, the server is down right now. Ok.";
        assert_eq!(
            chunks(&[text]),
            ["Unfortunately, the server is down right now.", "Ok."]
        );
        // From 16 chars and two words on, the first clause break is a cut.
        let out = chunks(&["Sure, I can check the weather in Hanoi, if you like. Ok."]);
        assert_eq!(
            out,
            [
                "Sure, I can check the weather in Hanoi,",
                "if you like.",
                "Ok."
            ]
        );
    }

    #[test]
    fn first_chunk_cuts_early_at_a_comma_after_two_words() {
        let out = chunks(&["Sounds good to everyone, I will look that up for you now. Ok."]);
        assert_eq!(
            out,
            [
                "Sounds good to everyone,",
                "I will look that up for you now.",
                "Ok."
            ]
        );
        // The same text streamed in tiny deltas gives the same chunks.
        let text = "Sounds good to everyone, I will look that up for you now. Ok.";
        let deltas = char_stream(text, 2);
        let refs: Vec<&str> = deltas.iter().map(String::as_str).collect();
        assert_eq!(chunks(&refs), out);
    }

    #[test]
    fn a_long_second_chunk_is_cut_at_its_first_clause_mark_after_50_chars() {
        let text = "This is the first one here. The second sentence is quite long and wanders on \
                    for a while, and then it finally stops here. Third.";
        let out = chunks(&[text]);
        assert_eq!(
            out,
            [
                "This is the first one here.",
                "The second sentence is quite long and wanders on for a while,",
                "and then it finally stops here.",
                "Third."
            ]
        );
        let deltas = char_stream(text, 3);
        let refs: Vec<&str> = deltas.iter().map(String::as_str).collect();
        assert_eq!(chunks(&refs), out);
        // A short second sentence is untouched, and the third chunk is never cut at a clause
        // mark (only where the playing time of the one before runs out: see `follow_limit`).
        let out = chunks(&[
            "This is the first one here. Second, short one. Third sentence is fairly long, and wanders on, then stops.",
        ]);
        assert_eq!(out[1], "Second, short one.");
        assert_eq!(
            out[2],
            "Third sentence is fairly long, and wanders on, then stops."
        );
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn first_chunk_breaks_at_a_dash_after_32_chars() {
        let head = "The forecast for the whole week looks calm and bright";
        for dash in [" -", "—", "–"] {
            let text = format!("{head}{dash} with a light breeze from the east.");
            let out = chunks(&[&text]);
            assert_eq!(out.len(), 2, "{out:?}");
            assert!(out[0].ends_with(dash.trim()), "{out:?}");
        }
        // A hyphen inside a word is not a clause mark.
        let text = format!(
            "{head} and well-known sunny spots stay warm all the way through the evening hours."
        );
        let out = chunks(&[&text]);
        assert!(out.iter().all(|c| !c.ends_with("well")), "{out:?}");
        assert_eq!(out.join(" "), text);
    }

    #[test]
    fn later_chunks_ignore_clause_marks() {
        let mut c = SentenceChunker::new();
        assert_eq!(
            c.push("First one is a longer sentence than before. "),
            ["First one is a longer sentence than before."]
        );
        assert_eq!(
            c.push("Second one is also a rather long sentence. "),
            ["Second one is also a rather long sentence."]
        );
        let out = c.push(
            "Third, with a comma and more words after it, and still more to say here, until done. ",
        );
        assert_eq!(
            out,
            [
                "Third, with a comma and more words after it, and still more to say here, until done."
            ]
        );
    }

    #[test]
    fn forced_split_prefers_last_clause_break() {
        let a = "alpha ".repeat(25); // 150 chars
        let b = "beta ".repeat(40); // 200 chars
        let text = format!("{}one, {}end.", a, b);
        // A later chunk, after one that plays long enough to hide any synthesis.
        let mut c = after_chunk(120);
        let mut out = c.push(&text);
        out.extend(c.finish());
        assert!(out[0].ends_with("one,"), "{out:?}");
        assert!(out[0].chars().count() <= MAX_CHUNK_CHARS);
        assert_eq!(out.join(" "), text);
    }

    #[test]
    fn text_up_to_300_chars_stays_in_one_chunk() {
        let text = "word ".repeat(55).trim_end().to_owned();
        let mut c = after_chunk(150);
        let mut out = c.push(&text);
        out.extend(c.finish());
        assert_eq!(out, [text]);
    }

    #[test]
    fn long_run_without_punctuation_is_split_on_space() {
        let text = "word ".repeat(120); // 600 chars, no punctuation; first chunk cut at 56
        let out = chunks(&[text.trim_end()]);
        assert!(out.len() >= 2, "{out:?}");
        assert!(out[0].chars().count() <= FIRST_SOFT_CUT_CHARS, "{out:?}");
        for chunk in &out[..out.len() - 1] {
            assert!(
                chunk.chars().count() <= MAX_CHUNK_CHARS,
                "{}",
                chunk.chars().count()
            );
            assert!(chunk.ends_with("word"), "split on a space, not mid-word");
        }
        assert_eq!(out.join(" "), text.trim_end());
    }

    #[test]
    fn long_run_streamed_matches_one_shot() {
        let text = "lorem ipsum ".repeat(60);
        assert_eq!(chunks_streamed(&text, 3), chunks(&[&text]));
        let text = format!("Hi there. {}", "lorem, ipsum dolor ".repeat(40));
        for size in [1, 2, 5] {
            assert_eq!(chunks_streamed(&text, size), chunks(&[&text]));
        }
    }

    /// The longest wait between one chunk ending and the next starting, in ms, by the cost
    /// model: chunks are synthesised one after the other from the start, and each plays as soon
    /// as it is ready and the one before has finished.
    fn modelled_gap_ms(chunks: &[String]) -> usize {
        let cost = |n: usize| SYNTH_FIXED_MS + SYNTH_MS_PER_CHAR * n;
        let length = |c: &String| c.chars().count();
        let mut ready = cost(length(&chunks[0]));
        let mut playing_until = ready + PLAY_MS_PER_CHAR * length(&chunks[0]);
        let mut worst = 0;
        for c in &chunks[1..] {
            ready += cost(length(c));
            worst = worst.max(ready.saturating_sub(playing_until));
            playing_until = ready.max(playing_until) + PLAY_MS_PER_CHAR * length(c);
        }
        worst
    }

    #[test]
    fn long_replies_without_punctuation_leave_no_audible_gap_by_the_cost_model() {
        // Where the first conjunction falls decides how short the first chunk is.
        let words = |n: usize, and_at: usize| {
            (0..n)
                .map(|i| if i == and_at { "and" } else { "plain" })
                .collect::<Vec<_>>()
                .join(" ")
        };
        let mut shapes = Vec::new();
        for n in [12, 20, 30, 45] {
            for and_at in [4, 5, 7, 10] {
                shapes.push(format!("{}.", words(n, and_at)));
            }
        }
        // Several sentences, short and long.
        shapes.push(format!(
            "This is a plain start of the answer. {} Then it ends here.",
            words(30, 6)
        ));
        shapes.push(format!("{} {}", words(25, 5), words(35, 9)));
        for text in &shapes {
            for size in [usize::MAX, 3] {
                let out = if size == usize::MAX {
                    chunks(&[text])
                } else {
                    chunks_streamed(text, size)
                };
                assert_eq!(out.join(" "), *text);
                if out[0].chars().count() < FIRST_CLAUSE_MIN_CHARS {
                    continue;
                }
                let gap = modelled_gap_ms(&out);
                assert!(
                    gap <= ALLOWED_GAP_MS,
                    "gap {gap} ms in {:?} ({} chars)",
                    out.iter().map(|c| c.chars().count()).collect::<Vec<_>>(),
                    text.len()
                );
            }
        }
    }

    #[test]
    fn a_chunk_after_a_short_one_is_cut_sooner_and_after_a_long_one_not_at_all() {
        assert_eq!(follow_limit(10), MIN_FOLLOW_CHARS);
        assert!(
            follow_limit(28) >= 90 && follow_limit(28) <= 100,
            "{}",
            follow_limit(28)
        );
        assert!(follow_limit(56) < MAX_CHUNK_CHARS);
        assert!(follow_limit(100) >= MAX_CHUNK_CHARS);
        // Longer first chunk, longer allowance.
        assert!(follow_limit(40) > follow_limit(30));
    }

    #[test]
    fn unspaced_text_hard_splits_late() {
        let blob = "あ".repeat(450);
        let out = chunks(&[&blob]);
        assert!(out.len() >= 2);
        assert_eq!(out.concat(), blob);
    }

    #[test]
    fn multilanguage() {
        assert_eq!(
            chunks(&["今日は晴れです。明日は雨です！傘を持って行ってください。"]),
            [
                "今日は晴れです。",
                "明日は雨です！",
                "傘を持って行ってください。"
            ]
        );
        assert_eq!(
            chunks(&["It is sunny today. It will rain tomorrow?"]),
            ["It is sunny today.", "It will rain tomorrow?"]
        );
        assert_eq!(
            chunks(&["Es ist schön. Möchten Sie mehr? Ça va très bien."]),
            ["Es ist schön.", "Möchten Sie mehr?", "Ça va très bien."]
        );
        assert_eq!(
            chunks(&["¿Cómo estás? Estoy bien."]),
            ["¿Cómo estás?", "Estoy bien."]
        );
        assert_eq!(chunks(&["Привет. Как дела?"]), ["Привет.", "Как дела?"]);
    }

    #[test]
    fn finish_flushes_remainder_and_resets() {
        let mut c = SentenceChunker::new();
        assert!(c.push("No final punctuation").is_empty());
        assert_eq!(c.finish().as_deref(), Some("No final punctuation"));
        assert_eq!(c.finish(), None);
        // Reusable, and the early-flush allowance is restored.
        assert_eq!(c.push("Hello. ").len(), 1);
        assert_eq!(c.finish(), None);
    }

    #[test]
    fn markup_only_chunks_are_dropped() {
        assert_eq!(chunks(&["Intro.\n---\n***\nOutro."]), ["Intro.", "Outro."]);
        assert_eq!(chunks(&["   \n\n  "]), Vec::<String>::new());
        assert_eq!(chunks(&["Wait ... "]), ["Wait ..."]);
    }

    #[test]
    fn sanitize_headers_bullets_and_numbering() {
        assert_eq!(sanitize_for_speech("## Weather today"), "Weather today");
        assert_eq!(sanitize_for_speech("- apples"), "apples");
        assert_eq!(sanitize_for_speech("* apples"), "apples");
        assert_eq!(sanitize_for_speech("+ apples"), "apples");
        assert_eq!(sanitize_for_speech("1. First item"), "First item");
        assert_eq!(sanitize_for_speech("12) Twelfth"), "Twelfth");
        assert_eq!(sanitize_for_speech("> quoted words"), "quoted words");
        assert_eq!(sanitize_for_speech("- [x] done task"), "done task");
        assert_eq!(sanitize_for_speech("3.14 is pi"), "3.14 is pi");
        assert_eq!(sanitize_for_speech("-5 degrees"), "-5 degrees");
    }

    #[test]
    fn sanitize_emphasis_and_code() {
        assert_eq!(
            sanitize_for_speech("This is **very** important."),
            "This is very important."
        );
        assert_eq!(
            sanitize_for_speech("This is *quite* good and _nice_ and __great__."),
            "This is quite good and nice and great."
        );
        assert_eq!(sanitize_for_speech("~~old~~ new"), "old new");
        assert_eq!(
            sanitize_for_speech("***bold italic*** text"),
            "bold italic text"
        );
        assert_eq!(
            sanitize_for_speech("Run `cargo test` now."),
            "Run cargo test now."
        );
        assert_eq!(
            sanitize_for_speech("Set my_var_name to 5"),
            "Set my_var_name to 5"
        );
        assert_eq!(sanitize_for_speech("**Done.**"), "Done.");
        assert_eq!(sanitize_for_speech("5 * 3 is 15"), "5 3 is 15");
    }

    #[test]
    fn sanitize_links_and_urls() {
        assert_eq!(
            sanitize_for_speech("See [the docs](https://x.dev/docs) for more."),
            "See the docs for more."
        );
        assert_eq!(
            sanitize_for_speech("![a cat](https://x.dev/c.png)"),
            "a cat"
        );
        assert_eq!(
            sanitize_for_speech("Go to https://example.com/path?q=1."),
            "Go to a link."
        );
        assert_eq!(
            sanitize_for_speech("Go to www.example.com, then stop"),
            "Go to a link, then stop"
        );
        assert_eq!(
            sanitize_for_speech("Mail <https://x.dev> now"),
            "Mail a link now"
        );
        assert_eq!(sanitize_for_speech("(see https://x.dev/a)"), "(see a link)");
        assert_eq!(sanitize_for_speech("[ref][1] text"), "ref text");
    }

    #[test]
    fn sanitize_code_tables_rules_html_emoji() {
        assert_eq!(
            sanitize_for_speech("Before\n```py\nprint(1)\n```\nAfter"),
            "Before. After"
        );
        assert_eq!(sanitize_for_speech("Text ```inline``` more"), "Text more");
        assert_eq!(sanitize_for_speech("Start\n```\nunclosed code"), "Start");
        assert_eq!(
            sanitize_for_speech("| Name | Age |\n|---|---|\n| Bo | 5 |"),
            "Name, Age. Bo, 5"
        );
        assert_eq!(sanitize_for_speech("---"), "");
        assert_eq!(
            sanitize_for_speech("Line<br>break <b>bold</b>"),
            "Linebreak bold"
        );
        assert_eq!(
            sanitize_for_speech("Great job 🎉👍 team ✨"),
            "Great job team"
        );
    }

    #[test]
    fn sanitize_whitespace_and_empty() {
        assert_eq!(
            sanitize_for_speech("  lots   of \t space \n\n here  "),
            "lots of space. here"
        );
        assert_eq!(sanitize_for_speech(""), "");
        assert_eq!(sanitize_for_speech("   "), "");
        assert_eq!(sanitize_for_speech("**"), "");
        assert_eq!(sanitize_for_speech("```\ncode only\n```"), "");
        assert_eq!(sanitize_for_speech("…"), "");
        assert_eq!(
            sanitize_for_speech("It is **really** sunny"),
            "It is really sunny"
        );
        assert_eq!(
            sanitize_for_speech("今日は**晴れ**です。"),
            "今日は晴れです。"
        );
    }

    #[test]
    fn sanitize_multi_line_adds_pauses() {
        assert_eq!(
            sanitize_for_speech("# Plan\n- Wake up\n- Eat."),
            "Plan. Wake up. Eat."
        );
        assert_eq!(sanitize_for_speech("Items:\n- a\n- b"), "Items: a. b");
    }

    #[test]
    fn chunker_then_sanitize_pipeline() {
        let text = "## Summary\nYou have **three** tasks: see [docs](https://x.dev).\n- Write code\n- Test it\n";
        let spoken: Vec<String> = chunks(&[text])
            .iter()
            .map(|c| sanitize_for_speech(c))
            .filter(|s| !s.is_empty())
            .collect();
        assert_eq!(
            spoken,
            [
                "Summary",
                "You have three tasks: see docs.",
                "Write code",
                "Test it"
            ]
        );
    }
}
