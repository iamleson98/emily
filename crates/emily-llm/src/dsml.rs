//! DeepSeek sometimes writes its native "DSML" tool-call markup as plain text in `content`
//! instead of returning real `tool_calls`:
//!
//! ```text
//! <｜DSML｜function_calls>
//! <｜DSML｜invoke name="run_command">
//! <｜DSML｜parameter name="command" string="true">ls</｜DSML｜parameter>
//! </｜DSML｜invoke>
//! </｜DSML｜function_calls>
//! ```
//!
//! The model also produces variants: doubled bars (`<｜｜DSML｜｜ calls>`), ASCII bars, spaces.
//! [`DsmlFilter`] sits between the content deltas and the event stream: text before the start
//! marker passes through (holding back only a possible marker prefix), the block is buffered and
//! parsed into tool calls.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

/// A tool call parsed from DSML markup.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DsmlCall {
    pub(crate) name: String,
    pub(crate) input: Value,
}

/// What one delta produced.
#[derive(Debug, Default)]
pub(crate) struct Pushed {
    /// Text safe to stream on.
    pub(crate) text: String,
    /// `(id, name)` of invokes whose name just became known.
    pub(crate) started: Vec<(String, String)>,
}

/// Streaming DSML interceptor for content deltas.
#[derive(Default)]
pub(crate) struct DsmlFilter {
    /// Text held back because it might be the start of a marker.
    held: String,
    /// The block being buffered, once its start marker was seen.
    block: Option<String>,
    /// Invokes of the current block already reported through `started`.
    announced: usize,
    /// Where the block is searched next (see [`SCAN_OVERLAP`]): everything before it was
    /// already looked at, so a long block is scanned once, not once per delta.
    scan_from: usize,
    /// Completed calls not yet taken by `finish`.
    calls: Vec<DsmlCall>,
    /// Calls taken so far plus pending (for ids).
    total: usize,
}

/// Bytes before the end of the block that are searched again with the next delta, so a tag split
/// between two deltas is still found. A tag longer than this is only found when the block ends
/// (the call is parsed from the whole block then, so nothing is lost but an early announcement).
const SCAN_OVERLAP: usize = 512;

#[allow(clippy::expect_used)] // patterns are literals checked by the tests
fn re(p: &str) -> Regex {
    Regex::new(p).expect("valid regex literal")
}

const TAG: &str = r"[｜|\s]*DSML[｜|\s]*";
static OPEN_INVOKE: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r#"<{TAG}invoke\s+name\s*=\s*["']([^"']*)["'][^>]*>"#
    ))
});
static INVOKE_CLOSE: LazyLock<Regex> = LazyLock::new(|| re(&format!(r"</{TAG}invoke[｜|\s]*>")));
static PARAM_OPEN: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r#"<{TAG}parameter\s+name\s*=\s*["']([^"']*)["']([^>]*)>"#
    ))
});
static PARAM_CLOSE: LazyLock<Regex> = LazyLock::new(|| re(&format!(r"</{TAG}parameter[｜|\s]*>")));
static CALLS_CLOSE: LazyLock<Regex> =
    LazyLock::new(|| re(&format!(r"</{TAG}(?:function_)?calls[｜|\s]*>")));
static STRING_FALSE: LazyLock<Regex> = LazyLock::new(|| re(r#"string\s*=\s*["']?false["']?"#));

#[derive(PartialEq)]
enum Marker {
    Full,
    Partial,
    No,
}

/// The largest char boundary of `s` that is at most `at`.
fn floor_boundary(s: &str, mut at: usize) -> usize {
    while !s.is_char_boundary(at) {
        at -= 1;
    }
    at
}

fn is_bar(c: char) -> bool {
    c == '｜' || c == '|'
}

/// Does `s` (which starts with `<`) look like a DSML start marker, or the beginning of one?
fn classify(s: &str) -> Marker {
    let rest = &s[1..];
    let t = rest.trim_start_matches(is_bar);
    if t.len() == rest.len() {
        return if rest.is_empty() {
            Marker::Partial
        } else {
            Marker::No
        };
    }
    let t = t.trim_start();
    if t.is_empty() || ("DSML".starts_with(t) && t.len() < 4) {
        Marker::Partial
    } else if t.starts_with("DSML") {
        Marker::Full
    } else {
        Marker::No
    }
}

impl DsmlFilter {
    /// Feed one content delta.
    pub(crate) fn push(&mut self, delta: &str) -> Pushed {
        // Nothing held and no tag in sight: the common case costs nothing.
        if self.block.is_none() && self.held.is_empty() && !delta.contains('<') {
            return Pushed {
                text: delta.to_owned(),
                started: Vec::new(),
            };
        }
        let mut out = Pushed::default();
        let mut input = delta.to_string();
        while !input.is_empty() {
            if let Some(block) = &mut self.block {
                block.push_str(&input);
                input.clear();
                let from = self.scan_from.min(block.len());
                let mut seen_to = from;
                for c in OPEN_INVOKE.captures_iter(&block[from..]) {
                    if let (Some(whole), Some(name)) = (c.get(0), c.get(1)) {
                        out.started.push((
                            format!("dsml_{}", self.total + self.announced),
                            name.as_str().to_string(),
                        ));
                        self.announced += 1;
                        seen_to = from + whole.end();
                    }
                }
                if let Some(end) = CALLS_CLOSE.find(&block[from..]).map(|m| from + m.end()) {
                    input = block.split_off(end);
                    let done = self.block.take().unwrap_or_default();
                    self.announced = 0;
                    self.scan_from = 0;
                    self.take_block(&done, true);
                } else {
                    self.scan_from = seen_to.max(floor_boundary(
                        block,
                        block.len().saturating_sub(SCAN_OVERLAP),
                    ));
                }
                continue;
            }
            self.held.push_str(&input);
            input.clear();
            let held = std::mem::take(&mut self.held);
            let mut keep_from = held.len();
            for (i, _) in held.match_indices('<') {
                match classify(&held[i..]) {
                    Marker::No => {}
                    Marker::Partial => {
                        keep_from = i;
                        break;
                    }
                    Marker::Full => {
                        out.text.push_str(&held[..i]);
                        self.block = Some(String::new());
                        self.scan_from = 0;
                        input = held[i..].to_string();
                        keep_from = usize::MAX;
                        break;
                    }
                }
            }
            if keep_from == usize::MAX {
                continue;
            }
            out.text.push_str(&held[..keep_from]);
            self.held = held[keep_from..].to_string();
        }
        out
    }

    /// The stream ended: release held text, parse a cut-off block, and hand over every call.
    /// Idempotent.
    pub(crate) fn finish(&mut self) -> (String, Vec<DsmlCall>) {
        let text = std::mem::take(&mut self.held);
        if let Some(block) = self.block.take() {
            self.announced = 0;
            self.scan_from = 0;
            self.take_block(&block, false);
        }
        (text, std::mem::take(&mut self.calls))
    }

    fn take_block(&mut self, block: &str, complete: bool) {
        let calls = parse_block(block, complete);
        self.total += calls.len();
        self.calls.extend(calls);
    }
}

fn parse_block(block: &str, complete: bool) -> Vec<DsmlCall> {
    let opens: Vec<(usize, usize, String)> = OPEN_INVOKE
        .captures_iter(block)
        .filter_map(|c| {
            let m = c.get(0)?;
            Some((m.start(), m.end(), c[1].to_string()))
        })
        .collect();
    let mut calls = Vec::new();
    for (k, (_, body_start, name)) in opens.iter().enumerate() {
        if name.is_empty() {
            continue;
        }
        let end = opens.get(k + 1).map_or(block.len(), |o| o.0);
        let seg = &block[*body_start..end];
        let closed = INVOKE_CLOSE.is_match(seg);
        let mut args = Map::new();
        let mut bad = false;
        let mut pos = 0;
        while let Some(c) = PARAM_OPEN.captures(&seg[pos..]) {
            let (Some(whole), Some(pname), Some(attrs)) = (c.get(0), c.get(1), c.get(2)) else {
                break;
            };
            let start = pos + whole.end();
            let Some(close) = PARAM_CLOSE.find(&seg[start..]) else {
                bad = true;
                break;
            };
            let raw = &seg[start..start + close.start()];
            pos = start + close.end();
            let value =
                if STRING_FALSE.is_match(attrs.as_str()) || !attrs.as_str().contains("string") {
                    serde_json::from_str::<Value>(raw.trim())
                        .unwrap_or_else(|_| Value::String(raw.to_string()))
                } else {
                    Value::String(raw.to_string())
                };
            args.insert(pname.as_str().to_string(), value);
        }
        let truncated = bad || (!closed && !complete);
        let input = if truncated {
            tracing::warn!(tool = %name, "DSML tool call was cut off");
            json!({
                "__invalid_arguments": "EOF while parsing: the tool call markup ended before it was complete",
                "__truncated": true,
            })
        } else {
            Value::Object(args)
        };
        calls.push(DsmlCall {
            name: name.clone(),
            input,
        });
    }
    calls
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCK: &str = "<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"run_command\">\n<｜｜DSML｜｜ parameter name=\"command\" string=\"true\">cd ~/x && ./calc</｜｜DSML｜｜ parameter>\n</｜｜DSML｜｜ invoke>\n</｜｜DSML｜｜ calls>";

    /// Feed `chunks`, return (streamed text, started names, calls).
    fn run(chunks: &[&str]) -> (String, Vec<String>, Vec<DsmlCall>) {
        let mut f = DsmlFilter::default();
        let mut text = String::new();
        let mut started = Vec::new();
        for c in chunks {
            let p = f.push(c);
            text.push_str(&p.text);
            started.extend(p.started.into_iter().map(|s| s.1));
        }
        let (rest, calls) = f.finish();
        text.push_str(&rest);
        (text, started, calls)
    }

    #[test]
    fn marker_split_at_every_position() {
        let full = format!("Sorry for the delay. {BLOCK}");
        let chars: Vec<char> = full.chars().collect();
        for i in 0..=chars.len() {
            let a: String = chars[..i].iter().collect();
            let b: String = chars[i..].iter().collect();
            let (text, started, calls) = run(&[&a, &b]);
            assert_eq!(text, "Sorry for the delay. ", "split {i}");
            assert_eq!(started, ["run_command"], "split {i}");
            assert_eq!(calls.len(), 1, "split {i}");
            assert_eq!(calls[0].input["command"], "cd ~/x && ./calc");
        }
        let one: Vec<String> = full.chars().map(String::from).collect();
        let refs: Vec<&str> = one.iter().map(String::as_str).collect();
        let (text, _, calls) = run(&refs);
        assert_eq!(text, "Sorry for the delay. ");
        assert_eq!(calls.len(), 1);
    }

    #[test]
    fn text_before_marker_streams_early() {
        let mut f = DsmlFilter::default();
        assert_eq!(f.push("Hello there. ").text, "Hello there. ");
        assert_eq!(f.push("a < b and 2 <").text, "a < b and 2 ");
        assert_eq!(f.push("3 ok").text, "<3 ok");
    }

    #[test]
    fn plain_angle_brackets_pass_through() {
        let (text, _, calls) = run(&["use <b>bold</b> and <|im_end|> x"]);
        assert_eq!(text, "use <b>bold</b> and <|im_end|> x");
        assert!(calls.is_empty());
        let (text, _, _) = run(&["end <｜"]);
        assert_eq!(text, "end <｜");
    }

    #[test]
    fn variants_of_bars_and_tags() {
        let documented = "<｜DSML｜function_calls><｜DSML｜invoke name=\"a\"><｜DSML｜parameter name=\"x\" string=\"true\">1</｜DSML｜parameter></｜DSML｜invoke></｜DSML｜function_calls>";
        let ascii = "<|DSML|function_calls><|DSML|invoke name=\"a\"><|DSML|parameter name=\"x\" string=\"true\">1</|DSML|parameter></|DSML|invoke></|DSML|function_calls>";
        for s in [documented, ascii] {
            let (text, started, calls) = run(&[s]);
            assert_eq!(text, "");
            assert_eq!(started, ["a"]);
            assert_eq!(calls[0].input, json!({"x": "1"}));
        }
    }

    #[test]
    fn multiple_invokes_and_json_params() {
        let s = "<｜DSML｜function_calls>\n<｜DSML｜invoke name=\"a\">\n<｜DSML｜parameter name=\"n\" string=\"false\">42</｜DSML｜parameter>\n<｜DSML｜parameter name=\"o\" string=\"false\">{\"k\": [1, true]}</｜DSML｜parameter>\n<｜DSML｜parameter name=\"s\" string=\"true\">42</｜DSML｜parameter>\n</｜DSML｜invoke>\n<｜DSML｜invoke name=\"b\"></｜DSML｜invoke>\n</｜DSML｜function_calls>";
        let (text, started, calls) = run(&[s]);
        assert_eq!(text, "");
        assert_eq!(started, ["a", "b"]);
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0].input,
            json!({"n": 42, "o": {"k": [1, true]}, "s": "42"})
        );
        assert_eq!(calls[1].name, "b");
        assert_eq!(calls[1].input, json!({}));
    }

    #[test]
    fn truncated_block_is_marked() {
        let s = "Starting now. <｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"run_command\">\n<｜｜DSML｜｜ parameter name=\"command\" string=\"true\">cd ~/Downloads && python3 - <<'EOF'\nprint(1)";
        let (text, started, calls) = run(&[s]);
        assert_eq!(text, "Starting now. ");
        assert_eq!(started, ["run_command"]);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].input["__truncated"], true);
        assert!(calls[0].input["__invalid_arguments"].is_string());
    }

    #[test]
    fn text_after_block_continues() {
        let (text, _, calls) = run(&[BLOCK, " Done."]);
        assert_eq!(text, " Done.");
        assert_eq!(calls.len(), 1);
    }

    #[test]
    fn a_long_block_is_found_whole_however_it_is_cut() {
        // A big parameter between two invokes: the announcements and the parsed calls are the
        // same for any delta size, though only the tail of the block is searched each time.
        let body = "x".repeat(5_000);
        let s = format!(
            "<｜DSML｜function_calls><｜DSML｜invoke name=\"a\"><｜DSML｜parameter name=\"p\" string=\"true\">{body}</｜DSML｜parameter></｜DSML｜invoke><｜DSML｜invoke name=\"b\"></｜DSML｜invoke></｜DSML｜function_calls>tail"
        );
        for size in [1, 7, 100, 4_096, s.chars().count()] {
            let chars: Vec<char> = s.chars().collect();
            let chunks: Vec<String> = chars.chunks(size).map(|c| c.iter().collect()).collect();
            let refs: Vec<&str> = chunks.iter().map(String::as_str).collect();
            let (text, started, calls) = run(&refs);
            assert!(text == "tail", "size {size}: {} chars of text", text.len());
            assert_eq!(started, ["a", "b"], "size {size}");
            assert_eq!(calls.len(), 2, "size {size}");
            assert_eq!(calls[0].input["p"].as_str().map(str::len), Some(5_000));
        }
    }

    #[test]
    fn plain_text_without_a_bracket_is_passed_on_untouched() {
        let mut f = DsmlFilter::default();
        assert_eq!(f.push("no markup here").text, "no markup here");
        // Held text (a possible marker start) takes the slow path until it is settled.
        assert_eq!(f.push("x <").text, "x ");
        assert_eq!(f.push("b").text, "<b");
        assert_eq!(f.push("plain again").text, "plain again");
    }
}
