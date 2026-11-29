//! The text work behind `edit_file`: apply one or more exact replacements to a text, all or
//! nothing, and say which lines changed. No file access here, so it is easy to test.
//!
//! Rules:
//! - Nothing is normalized silently. The one exception is the line ending: when the only
//!   mismatch is CRLF against LF (common for files made on Windows), the text still matches, and
//!   the new text is written with the file's own line endings.
//! - A `find` that is missing or not unique is an error that tells the model how to fix it
//!   (where it occurs, what is close). Nothing is written then.
//! - Edits apply in order; each one sees the result of the one before it.

use std::fmt::Write as _;

/// Edits in one call (a sanity limit).
pub(crate) const MAX_EDITS: usize = 50;
/// Line numbers listed in an error before "and N more".
const LIST_LIMIT: usize = 8;

/// One exact replacement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EditSpec {
    pub find: String,
    pub replace: String,
    /// Replace every match instead of requiring exactly one.
    pub all: bool,
}

/// The outcome of [`apply_edits`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Applied {
    /// The new text.
    pub text: String,
    /// How many places were replaced (an `all` edit counts every match).
    pub places: usize,
    /// The changed lines of the new text, 1-based and inclusive, sorted and merged.
    pub lines: Vec<(usize, usize)>,
}

/// 1-based line number of byte offset `pos` in `text`.
fn line_of(text: &str, pos: usize) -> usize {
    text.as_bytes()[..pos.min(text.len())]
        .iter()
        .filter(|b| **b == b'\n')
        .count()
        + 1
}

fn to_lf(s: &str) -> String {
    s.replace("\r\n", "\n")
}

fn to_crlf(s: &str) -> String {
    to_lf(s).replace('\n', "\r\n")
}

/// Whether the file's own line ending is CRLF (at least as many CRLF as bare LF).
fn file_uses_crlf(text: &str) -> bool {
    let crlf = text.matches("\r\n").count();
    let lf = text.matches('\n').count() - crlf;
    crlf > 0 && crlf >= lf
}

/// "12, 40 and 88" (at most [`LIST_LIMIT`] numbers).
fn list_numbers(nums: &[usize]) -> String {
    let shown: Vec<String> = nums
        .iter()
        .take(LIST_LIMIT)
        .map(ToString::to_string)
        .collect();
    if nums.len() > LIST_LIMIT {
        format!("{}, and {} more", shown.join(", "), nums.len() - LIST_LIMIT)
    } else {
        join_and(&shown)
    }
}

/// "a", "a and b", "a, b and c".
pub(crate) fn join_and(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }
}

/// A short, single-line excerpt for an error message.
fn excerpt(s: &str) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > 60 {
        let cut: String = flat.chars().take(60).collect();
        format!("{cut}…")
    } else {
        flat
    }
}

/// Lines of `text` that contain `needle` (trimmed), 1-based, at most `limit`.
fn lines_containing(text: &str, needle: &str, limit: usize) -> Vec<usize> {
    let needle = needle.trim();
    if needle.chars().count() < 3 {
        return Vec::new();
    }
    text.lines()
        .enumerate()
        .filter(|(_, l)| l.contains(needle))
        .map(|(i, _)| i + 1)
        .take(limit)
        .collect()
}

fn collapse(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Why `find` was not found, with a hint to fix it.
fn not_found_hint(text: &str, find: &str) -> String {
    let first = find.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let near = lines_containing(text, first, 5);
    let collapsed = collapse(find);
    if !collapsed.is_empty() && collapse(text).contains(&collapsed) {
        let at = if near.is_empty() {
            String::new()
        } else {
            format!(" (it starts near line {})", near[0])
        };
        return format!(
            "`find` not found, but the same words exist with different spaces, indentation or \
             line breaks{at}. Use read_file to copy the exact text."
        );
    }
    if near.is_empty() {
        "`find` not found. Nothing in the file looks like it; use search_files or read_file \
         to find the right place. It must match exactly, including spaces and line breaks."
            .to_owned()
    } else {
        format!(
            "`find` not found. Its first line, `{}`, appears at line {}, but the rest does not \
             match; use read_file to copy the exact text, including spaces and line breaks.",
            excerpt(first),
            list_numbers(&near)
        )
    }
}

/// The ways to write `find`/`replace` so they fit `text`: exactly as given first, then with the
/// line endings of the file.
fn candidates(text: &str, find: &str, replace: &str) -> Vec<(String, String)> {
    let crlf_file = file_uses_crlf(text);
    let mut out = vec![(find.to_owned(), replace.to_owned())];
    if crlf_file && find.contains('\n') && !find.contains("\r\n") {
        out.push((to_crlf(find), to_crlf(replace)));
    }
    if find.contains("\r\n") && !text.contains("\r\n") {
        out.push((to_lf(find), to_lf(replace)));
    }
    out
}

/// Move a position of the old text to the new text. `repls` are the replacements, ascending:
/// `(start, end, new_len)` in old coordinates. A position inside a replaced part goes to the
/// start (`to_end` false) or the end (`to_end` true) of what replaced it.
fn shift(pos: usize, repls: &[(usize, usize, usize)], to_end: bool) -> usize {
    let mut delta: isize = 0;
    for &(s, e, n) in repls {
        if pos >= e {
            delta += n as isize - (e - s) as isize;
        } else if pos > s {
            let start = (s as isize + delta) as usize;
            return if to_end { start + n } else { start };
        } else {
            break;
        }
    }
    (pos as isize + delta) as usize
}

/// Apply `edits` to `text`, in order. All succeed or the error says which one failed and why.
pub(crate) fn apply_edits(text: &str, edits: &[EditSpec]) -> Result<Applied, String> {
    let n = edits.len();
    let crlf_file = file_uses_crlf(text);
    let mut cur = text.to_owned();
    // Byte ranges (in `cur`) of everything replaced so far.
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut places = 0;
    for (i, edit) in edits.iter().enumerate() {
        let label = if n > 1 {
            format!("edit {} of {n}: ", i + 1)
        } else {
            String::new()
        };
        let fail = |msg: String| -> String {
            if n > 1 {
                format!("{label}{msg} Nothing was changed.")
            } else {
                msg
            }
        };
        if edit.find.is_empty() {
            return Err(fail("`find` must not be empty.".into()));
        }
        let chosen = candidates(&cur, &edit.find, &edit.replace)
            .into_iter()
            .find(|(f, _)| cur.contains(f.as_str()));
        let Some((find, mut replace)) = chosen else {
            return Err(fail(not_found_hint(&cur, &edit.find)));
        };
        // New line breaks follow the file's own style.
        if crlf_file && replace.contains('\n') {
            replace = to_crlf(&replace);
        }
        let starts: Vec<usize> = cur.match_indices(find.as_str()).map(|(p, _)| p).collect();
        if starts.len() > 1 && !edit.all {
            let mut lines: Vec<usize> = starts.iter().map(|p| line_of(&cur, *p)).collect();
            lines.dedup();
            let place = match lines.as_slice() {
                [one] => format!("on line {one}"),
                many => format!("at lines {}", list_numbers(many)),
            };
            return Err(fail(format!(
                "`find` matches {} times, {place}. Add more surrounding text to make it \
                 unique, or set all=true to replace every match.",
                starts.len(),
            )));
        }
        let used: &[usize] = if edit.all { &starts } else { &starts[..1] };
        let mut next = String::with_capacity(cur.len());
        let mut repls = Vec::with_capacity(used.len());
        let mut new_ranges = Vec::with_capacity(used.len());
        let mut at = 0;
        for &s in used {
            next.push_str(&cur[at..s]);
            let start_new = next.len();
            next.push_str(&replace);
            new_ranges.push((start_new, next.len()));
            repls.push((s, s + find.len(), replace.len()));
            at = s + find.len();
        }
        next.push_str(&cur[at..]);
        for r in &mut ranges {
            *r = (shift(r.0, &repls, false), shift(r.1, &repls, true));
        }
        ranges.extend(new_ranges);
        places += used.len();
        cur = next;
    }
    Ok(Applied {
        lines: line_spans(&cur, &ranges),
        text: cur,
        places,
    })
}

/// The lines touched by byte `ranges` of `text`, sorted and merged.
fn line_spans(text: &str, ranges: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut spans: Vec<(usize, usize)> = ranges
        .iter()
        .map(|&(a, b)| {
            let first = line_of(text, a);
            // A change that ends with a line break ends on the line before the next one.
            let end = if b > a && text.as_bytes().get(b - 1) == Some(&b'\n') {
                b - 1
            } else {
                b
            };
            (first, line_of(text, end).max(first))
        })
        .collect();
    spans.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    for (a, b) in spans {
        match merged.last_mut() {
            Some(last) if a <= last.1 + 1 => last.1 = last.1.max(b),
            _ => merged.push((a, b)),
        }
    }
    merged
}

/// "line 40", "lines 40 to 46", "lines 12, 40 and 88 to 90" (at most six spans).
pub(crate) fn describe_lines(lines: &[(usize, usize)]) -> String {
    let parts: Vec<String> = lines
        .iter()
        .take(6)
        .map(|&(a, b)| {
            if a == b {
                a.to_string()
            } else {
                format!("{a} to {b}")
            }
        })
        .collect();
    let mut out = join_and(&parts);
    if lines.len() > 6 {
        let _ = write!(out, " and {} more places", lines.len() - 6);
    }
    let single = lines.len() == 1 && lines[0].0 == lines[0].1;
    format!("{} {out}", if single { "line" } else { "lines" })
}

/// What was done, as a deed in the past tense without a final full stop:
/// "edited lines 40 to 46 of src/main.rs", "changed 2 places in config.rs (lines 12 and 40)".
pub(crate) fn describe_done(applied: &Applied, shown: &str) -> String {
    if applied.places == 1 && applied.lines.len() == 1 {
        let what = describe_lines(&applied.lines);
        format!("edited {what} of {shown}")
    } else {
        format!(
            "changed {} places in {shown} ({})",
            applied.places,
            describe_lines(&applied.lines)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(find: &str, replace: &str) -> EditSpec {
        EditSpec {
            find: find.into(),
            replace: replace.into(),
            all: false,
        }
    }

    fn all(find: &str, replace: &str) -> EditSpec {
        EditSpec {
            all: true,
            ..e(find, replace)
        }
    }

    #[test]
    fn single_edit_reports_its_line() {
        let a = apply_edits("a\nb\nc\n", &[e("b", "B")]).unwrap();
        assert_eq!(a.text, "a\nB\nc\n");
        assert_eq!(a.lines, [(2, 2)]);
        assert_eq!(describe_done(&a, "x.rs"), "edited line 2 of x.rs");
    }

    #[test]
    fn a_multi_line_replacement_reports_a_span() {
        let a = apply_edits("a\nb\nc\n", &[e("b", "b1\nb2\nb3")]).unwrap();
        assert_eq!(a.lines, [(2, 4)]);
        assert_eq!(describe_done(&a, "x"), "edited lines 2 to 4 of x");
        // A replacement ending with a line break does not claim the next line.
        let a = apply_edits("a\nb\nc\n", &[e("b\n", "b1\nb2\n")]).unwrap();
        assert_eq!(a.text, "a\nb1\nb2\nc\n");
        assert_eq!(a.lines, [(2, 3)]);
    }

    #[test]
    fn several_places_are_listed() {
        let a = apply_edits("x\nfoo\nx\nx\nfoo\n", &[all("foo", "bar")]).unwrap();
        assert_eq!(a.places, 2);
        assert_eq!(
            describe_done(&a, "config.rs"),
            "changed 2 places in config.rs (lines 2 and 5)"
        );
    }

    #[test]
    fn edits_apply_in_order_and_lines_follow_later_shifts() {
        let text = "one\ntwo\nthree\nfour\n";
        let a = apply_edits(
            text,
            &[e("four", "FOUR"), e("one", "1\n1b\n1c"), e("1b", "B")],
        )
        .unwrap();
        assert_eq!(a.text, "1\nB\n1c\ntwo\nthree\nFOUR\n");
        // "1", "B", "1c" are lines 1-3 (merged), FOUR is line 6.
        assert_eq!(a.lines, [(1, 3), (6, 6)]);
        assert_eq!(a.places, 3);
        // The second edit sees the first one's result.
        let a = apply_edits("a", &[e("a", "b"), e("b", "c")]).unwrap();
        assert_eq!(a.text, "c");
    }

    #[test]
    fn a_failing_edit_is_named_and_nothing_is_applied() {
        let err = apply_edits("a b c", &[e("a", "1"), e("zzz", "2")]).unwrap_err();
        assert!(err.starts_with("edit 2 of 2: "), "{err}");
        assert!(err.contains("not found"), "{err}");
        assert!(err.ends_with("Nothing was changed."), "{err}");
        let err = apply_edits("a a", &[e("a", "1")]).unwrap_err();
        assert!(!err.contains("edit 1 of"), "{err}");
    }

    #[test]
    fn ambiguity_lists_the_lines() {
        let text = "x\nfoo\nx\nfoo\nx\nfoo\n";
        let err = apply_edits(text, &[e("foo", "bar")]).unwrap_err();
        assert!(err.contains("3 times, at lines 2, 4 and 6"), "{err}");
        assert!(err.contains("all=true"), "{err}");
        let many = "foo\n".repeat(12);
        let err = apply_edits(&many, &[e("foo", "bar")]).unwrap_err();
        assert!(err.contains("12 times, at lines 1, 2, 3, 4, 5, 6, 7, 8, and 4 more"));
    }

    #[test]
    fn not_found_helps() {
        let text = "fn main() {\n    println!(\"hi\");\n}\n";
        // Different indentation: same words.
        let err = apply_edits(text, &[e("fn main() {\nprintln!(\"hi\");", "x")]).unwrap_err();
        assert!(err.contains("different spaces, indentation"), "{err}");
        // First line exists, rest differs.
        let err = apply_edits(text, &[e("fn main() {\n    other();", "x")]).unwrap_err();
        assert!(err.contains("appears at line 1"), "{err}");
        // Nothing like it.
        let err = apply_edits(text, &[e("qqqqq", "x")]).unwrap_err();
        assert!(err.contains("Nothing in the file looks like it"), "{err}");
        assert!(apply_edits(text, &[e("", "x")]).is_err());
    }

    #[test]
    fn crlf_files_match_lf_finds_and_keep_their_endings() {
        let text = "a\r\nb\r\nc\r\n";
        let a = apply_edits(text, &[e("a\nb", "x\ny\nz")]).unwrap();
        assert_eq!(a.text, "x\r\ny\r\nz\r\nc\r\n");
        assert_eq!(a.lines, [(1, 3)]);
        // Single-line find, multi-line replace: new breaks follow the file.
        let a = apply_edits(text, &[e("b", "b1\nb2")]).unwrap();
        assert_eq!(a.text, "a\r\nb1\r\nb2\r\nc\r\n");
        // An exact CRLF find works too.
        let a = apply_edits(text, &[e("a\r\nb", "q")]).unwrap();
        assert_eq!(a.text, "q\r\nc\r\n");
    }

    #[test]
    fn crlf_in_find_matches_an_lf_file() {
        let a = apply_edits("a\nb\nc\n", &[e("a\r\nb", "x\r\ny")]).unwrap();
        assert_eq!(a.text, "x\ny\nc\n");
    }

    #[test]
    fn lf_files_stay_lf() {
        let a = apply_edits("a\nb\n", &[e("a", "x\ny")]).unwrap();
        assert_eq!(a.text, "x\ny\nb\n");
        assert!(!a.text.contains('\r'));
    }

    #[test]
    fn deleting_text_reports_the_line() {
        let a = apply_edits("a\nb\nc\n", &[e("b\n", "")]).unwrap();
        assert_eq!(a.text, "a\nc\n");
        assert_eq!(a.lines, [(2, 2)]);
    }

    #[test]
    fn unicode_is_safe() {
        let a = apply_edits("héllo wörld\nñ", &[e("wörld", "welt"), e("ñ", "n")]).unwrap();
        assert_eq!(a.text, "héllo welt\nn");
        assert_eq!(a.lines, [(1, 2)]);
    }
}
