//! Turn a web page into compact text for the model: drop page chrome, then optionally keep only
//! the parts that match what the model is looking for.

use std::sync::OnceLock;

use regex::Regex;

use super::truncate_with_note;
use crate::error::AgentError;

const RENDER_WIDTH: usize = 100;
/// A `<main>`/`<article>` is used alone only when its text is at least this long.
const MAIN_MIN_CHARS: usize = 800;

/// Render HTML as plain text, with no link URLs and no extra blank lines.
fn render(body: &[u8]) -> Result<String, AgentError> {
    html2text::config::plain_no_decorate()
        .string_from_read(body, RENDER_WIDTH)
        .map(|t| collapse_blank_lines(&t))
        .map_err(|e| AgentError::tool(format!("could not parse the page: {e}")))
}

pub(super) fn collapse_blank_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blank = 0;
    for line in text.lines().map(str::trim_end) {
        if line.is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
        } else {
            blank = 0;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.trim().to_owned()
}

/// HTML to text without page chrome. Falls back to the plain conversion if cleaning fails.
pub(super) fn html_to_clean_text(body: &[u8]) -> Result<String, AgentError> {
    let plain = render(body)?;
    let cleaned = std::panic::catch_unwind(|| clean_html(body))
        .ok()
        .flatten()
        .filter(|t| !t.trim().is_empty());
    let out = cleaned.unwrap_or_else(|| plain.clone());
    tracing::debug!(
        before = plain.chars().count(),
        after = out.chars().count(),
        "fetch_url: cleaned page text"
    );
    Ok(out)
}

fn chrome_regexes() -> &'static [Regex] {
    static RE: OnceLock<Vec<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        let tags = [
            // Not <header> (an article's own header holds its title) and not <form> (some
            // sites wrap the whole page in one); menus inside them go with <nav> and the
            // menu-run filter.
            "script", "style", "noscript", "nav", "footer", "aside", "svg", "iframe", "template",
        ];
        let mut v: Vec<Regex> = tags
            .iter()
            .filter_map(|t| Regex::new(&format!(r"(?is)<{t}\b[^>]*>.*?</{t}\s*>")).ok())
            .collect();
        v.extend(Regex::new(r"(?s)<!--.*?-->").ok());
        // Navigation / banner / footer by role (best effort, not nesting-aware).
        v.extend(
            Regex::new(
                r#"(?is)<(div|section|ul)\b[^>]*\brole\s*=\s*["'](?:navigation|banner|contentinfo)["'][^>]*>.*?</(?:div|section|ul)\s*>"#,
            )
            .ok(),
        );
        v
    })
}

fn main_regexes() -> &'static [Regex] {
    static RE: OnceLock<Vec<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        ["main", "article"]
            .iter()
            .filter_map(|t| Regex::new(&format!(r"(?is)<{t}\b[^>]*>(.*)</{t}\s*>")).ok())
            .collect()
    })
}

fn title_of(html: &str) -> Option<String> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let re = RE
        .get_or_init(|| Regex::new(r"(?is)<title\b[^>]*>(.*?)</title\s*>").ok())
        .as_ref()?;
    let raw = re.captures(html)?.get(1)?.as_str();
    let t = html2text::from_read(raw.as_bytes(), 200).ok()?;
    let t = t.split_whitespace().collect::<Vec<_>>().join(" ");
    (!t.is_empty()).then_some(t)
}

fn clean_html(body: &[u8]) -> Option<String> {
    let mut html = String::from_utf8_lossy(body).into_owned();
    let title = title_of(&html);
    for re in chrome_regexes() {
        html = re.replace_all(&html, " ").into_owned();
    }
    let mut text = None;
    for re in main_regexes() {
        if let Some(inner) = re.captures(&html).and_then(|c| c.get(1)) {
            let t = render(inner.as_str().as_bytes()).ok()?;
            if t.chars().count() >= MAIN_MIN_CHARS {
                text = Some(t);
                break;
            }
        }
    }
    let text = match text {
        Some(t) => t,
        None => render(html.as_bytes()).ok()?,
    };
    let mut text = drop_menu_runs(&text);
    if let Some(title) = title
        && !text.contains(&title)
    {
        text = format!("{title}\n\n{text}");
    }
    Some(text)
}

/// A short line without sentence punctuation: typical of menus and link lists.
fn is_menu_line(line: &str) -> bool {
    let l = line.trim();
    !l.is_empty()
        && l.split_whitespace().count() < 5
        && !l.ends_with(['.', '!', '?', ':', ';', '"', '\u{201d}'])
}

/// Remove runs of 3 or more menu-like lines (blank lines do not break a run). The first
/// non-blank line (the title) is always kept.
fn drop_menu_runs(text: &str) -> String {
    fn flush(run: &mut Vec<usize>, drop: &mut [bool]) {
        if run.len() >= 3 {
            for &i in run.iter() {
                drop[i] = true;
            }
        }
        run.clear();
    }
    let lines: Vec<&str> = text.lines().collect();
    let mut drop = vec![false; lines.len()];
    let mut run = Vec::new();
    let first = lines.iter().position(|l| !l.trim().is_empty());
    for (i, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        if Some(i) != first && is_menu_line(line) {
            run.push(i);
        } else {
            flush(&mut run, &mut drop);
        }
    }
    flush(&mut run, &mut drop);
    let kept: Vec<&str> = lines
        .iter()
        .zip(&drop)
        .filter(|(_, d)| !**d)
        .map(|(l, _)| *l)
        .collect();
    collapse_blank_lines(&kept.join("\n"))
}

const STOPWORDS: &[&str] = &[
    "the", "a", "an", "of", "for", "to", "in", "on", "at", "is", "are", "was", "were", "and", "or",
    "what", "when", "where", "who", "how", "which", "does", "do", "did", "with", "about", "from",
    "this", "that", "it", "its", "be", "by", "as",
];

fn words(s: &str) -> impl Iterator<Item = String> + '_ {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
}

fn focus_terms(focus: &str) -> Vec<String> {
    words(focus)
        .filter(|w| w.chars().any(|c| c.is_ascii_digit()) || !STOPWORDS.contains(&w.as_str()))
        .collect()
}

/// Equal, or one is a prefix of the other (at least 4 letters, at most 3 extra): "price" matches
/// "prices".
fn term_matches(term: &str, word: &str) -> bool {
    if term == word {
        return true;
    }
    let (short, long) = if term.len() <= word.len() {
        (term, word)
    } else {
        (word, term)
    };
    short.chars().count() >= 4
        && !short.chars().any(|c| c.is_ascii_digit())
        && long.starts_with(short)
        && long.len() - short.len() <= 3
}

fn block_score(block: &str, terms: &[String]) -> usize {
    let ws: Vec<String> = words(block).collect();
    terms
        .iter()
        .filter(|t| ws.iter().any(|w| term_matches(t, w)))
        .count()
}

/// Keep the first block (title), the best-matching blocks and one neighbour of each, in page
/// order, within `max_chars`. With no match: the start of the page plus a note.
pub(super) fn apply_focus(text: &str, focus: &str, max_chars: usize) -> String {
    let terms = focus_terms(focus);
    let blocks: Vec<&str> = text
        .split("\n\n")
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .collect();
    let scores: Vec<usize> = blocks.iter().map(|b| block_score(b, &terms)).collect();
    if terms.is_empty() || scores.iter().all(|&s| s == 0) {
        let mut out = truncate_with_note(text.to_owned(), max_chars);
        out.push_str("\n(nothing matched the focus; this is the start of the page)");
        return out;
    }
    let mut order: Vec<usize> = (0..blocks.len()).filter(|&i| scores[i] > 0).collect();
    order.sort_by_key(|&i| (std::cmp::Reverse(scores[i]), i));
    let mut keep = vec![false; blocks.len()];
    let mut used = 0;
    let mut take = |i: usize| {
        let cost = blocks[i].chars().count() + 2;
        if !keep[i] && used + cost <= max_chars {
            keep[i] = true;
            used += cost;
        }
    };
    take(0);
    for &i in &order {
        take(i);
    }
    for &i in &order {
        if i > 0 {
            take(i - 1);
        }
        if i + 1 < blocks.len() {
            take(i + 1);
        }
    }
    let out = blocks
        .iter()
        .zip(&keep)
        .filter(|(_, k)| **k)
        .map(|(b, _)| *b)
        .collect::<Vec<_>>()
        .join("\n\n");
    // One oversized block can still exceed the cap.
    truncate_with_note(out, max_chars)
}

/// At most this many links are listed.
pub(super) const MAX_LINKS: usize = 40;
const MAX_LINK_TEXT_CHARS: usize = 80;

fn link_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?is)<a\b[^>]*?\bhref\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))[^>]*>(.*?)</a\s*>"#,
        )
        .ok()
    })
    .as_ref()
}

fn tag_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)<[^>]*>").ok()).as_ref()
}

fn decode_entities(s: &str) -> String {
    s.replace("&nbsp;", " ")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// The page's links as (text, absolute http(s) URL), in page order, without scripts, styles,
/// duplicates, links with no text, or links to another spot on the same page. With `focus`,
/// links whose text or URL holds one of its words come first. At most [`MAX_LINKS`].
pub(super) fn page_links(
    body: &[u8],
    base: &reqwest::Url,
    focus: Option<&str>,
) -> Vec<(String, String)> {
    let (Some(link_re), Some(tag_re)) = (link_regex(), tag_regex()) else {
        return Vec::new();
    };
    let mut html = String::from_utf8_lossy(body).into_owned();
    for re in chrome_regexes().iter().take(2) {
        // <script> and <style> only: menus are real links the user may want to follow.
        html = re.replace_all(&html, " ").into_owned();
    }
    let mut seen = std::collections::HashSet::new();
    let mut links = Vec::new();
    for c in link_re.captures_iter(&html) {
        let Some(href) = c.get(1).or(c.get(2)).or(c.get(3)) else {
            continue;
        };
        let Ok(mut url) = base.join(decode_entities(href.as_str().trim()).as_str()) else {
            continue;
        };
        if !matches!(url.scheme(), "http" | "https") {
            continue;
        }
        let same_page = {
            let mut a = url.clone();
            let mut b = base.clone();
            a.set_fragment(None);
            b.set_fragment(None);
            a == b
        };
        url.set_fragment(None);
        if same_page || !seen.insert(url.to_string()) {
            continue;
        }
        let raw = c.get(4).map_or("", |m| m.as_str());
        let text = decode_entities(&tag_re.replace_all(raw, " "));
        let text: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if text.is_empty() {
            continue;
        }
        let text = if text.chars().count() > MAX_LINK_TEXT_CHARS {
            let cut: String = text.chars().take(MAX_LINK_TEXT_CHARS).collect();
            format!("{cut}…")
        } else {
            text
        };
        links.push((text, url.to_string()));
    }
    if let Some(focus) = focus {
        let words: Vec<String> = focus
            .split_whitespace()
            .filter(|w| w.chars().count() > 2)
            .map(str::to_lowercase)
            .collect();
        let hit = |(t, u): &(String, String)| {
            let (t, u) = (t.to_lowercase(), u.to_lowercase());
            words
                .iter()
                .any(|w| t.contains(w.as_str()) || u.contains(w.as_str()))
        };
        // Stable: matching links first, each group still in page order.
        links.sort_by_key(|l| !hit(l));
    }
    links.truncate(MAX_LINKS);
    links
}

/// The links as a numbered list for the model, or nothing when there are none.
pub(super) fn format_links(links: &[(String, String)]) -> String {
    if links.is_empty() {
        return "\n\n[no links found on the page]".to_owned();
    }
    let mut out = String::from("\n\nLinks on the page (open one with fetch_url to follow it):");
    for (i, (text, url)) in links.iter().enumerate() {
        out.push_str(&format!("\n{}. {text} — {url}", i + 1));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn long_para(topic: &str) -> String {
        format!(
            "{topic} is described here in a full sentence. It goes on for a while, with several \
             clauses, so that the paragraph is clearly real content and not a menu entry. "
        )
        .repeat(2)
    }

    #[test]
    fn chrome_is_removed() {
        let html = "<html><head><title>My Page</title><script>var secret=1;</script></head><body>\
            <nav><a href='/'>HomeLink</a></nav><header><nav>BannerText</nav></header>\
            <form><p>Real content paragraph here, with enough words to be a sentence.</p></form>\
            <article><header><h1>ArticleTitle</h1></header></article>\
            <aside>SidebarText</aside><footer>FooterText</footer>\
            <svg><text>SvgText</text></svg></body></html>";
        let t = html_to_clean_text(html.as_bytes()).unwrap();
        assert!(t.contains("Real content paragraph"), "{t}");
        assert!(t.contains("ArticleTitle"), "{t}");
        for gone in [
            "HomeLink",
            "BannerText",
            "SidebarText",
            "FooterText",
            "SvgText",
            "secret",
        ] {
            assert!(!t.contains(gone), "{gone} in {t}");
        }
        assert!(t.starts_with("My Page"), "{t}");
    }

    #[test]
    fn main_preferred_when_large() {
        let big = long_para("Main topic").repeat(3);
        let html = format!(
            "<body><div>OutsideText stuff in a div.</div><main><h1>Heading</h1><p>{big}</p></main></body>"
        );
        let t = html_to_clean_text(html.as_bytes()).unwrap();
        assert!(t.contains("Main topic"));
        assert!(!t.contains("OutsideText"));
        // A tiny <article> is not enough: everything stays.
        let html = "<body><div>OutsideText stuff in a div.</div><article>tiny</article></body>";
        let t = html_to_clean_text(html.as_bytes()).unwrap();
        assert!(t.contains("OutsideText") && t.contains("tiny"));
    }

    #[test]
    fn menu_runs_dropped_paragraphs_kept() {
        let html = "<body><h1>Title</h1><ul><li>Home</li><li>About us</li><li>Contact</li>\
            <li>Careers</li></ul><p>This is a real paragraph with a sentence.</p>\
            <ul><li>Short item</li><li>Another item</li></ul><p>Done.</p></body>";
        let t = html_to_clean_text(html.as_bytes()).unwrap();
        assert!(!t.contains("Careers") && !t.contains("About us"), "{t}");
        assert!(t.contains("real paragraph"));
        assert!(t.contains("Short item") && t.contains("Another item"));
        assert!(t.contains("Title"));
    }

    #[test]
    fn malformed_html_does_not_panic() {
        for html in [
            "<<<>>><div><p>unclosed <b>bold",
            "<script>never closed",
            "<nav><main>x</nav></main><article",
            "<title>",
            "\u{0}\u{1}<html",
            "",
        ] {
            let _ = html_to_clean_text(html.as_bytes());
        }
        let t = html_to_clean_text(b"<div><p>unclosed <b>bold text").unwrap();
        assert!(t.contains("bold text"));
    }

    #[test]
    fn focus_keeps_matches_in_order_with_title() {
        let text = format!(
            "Shop Title\n\n{a}\n\nOpening hours are 9 to 5 on weekdays.\n\n{b}\n\n{c}\n\n\
             The iPhone 17 price is 799 dollars.\n\n{d}",
            a = long_para("Intro"),
            b = long_para("Filler one"),
            c = long_para("Filler two"),
            d = long_para("Tail"),
        );
        let out = apply_focus(&text, "iPhone 17 prices", 600);
        assert!(out.starts_with("Shop Title"));
        assert!(out.contains("799 dollars"));
        assert!(!out.contains("Intro"));
        let out = apply_focus(&text, "opening hours", 3000);
        let i = out.find("Opening hours").unwrap();
        let j = out.find("799").unwrap_or(usize::MAX);
        assert!(out.starts_with("Shop Title") && i < j);
    }

    #[test]
    fn focus_without_match_falls_back() {
        let text = format!("Title\n\n{}", long_para("Alpha"));
        let out = apply_focus(&text, "zebra crossing", 3000);
        assert!(out.starts_with("Title"));
        assert!(out.ends_with("(nothing matched the focus; this is the start of the page)"));
        let long = "word ".repeat(2000);
        let out = apply_focus(&long, "zebra", 100);
        assert!(out.contains("[truncated]") && out.ends_with("start of the page)"));
    }

    #[test]
    fn prefix_matching() {
        assert!(term_matches("price", "prices"));
        assert!(term_matches("prices", "price"));
        assert!(!term_matches("car", "cart"));
        assert!(term_matches("17", "17"));
        assert!(!term_matches("17", "170"));
    }

    // Before/after sizes on realistic pages; run with `--nocapture`.
    #[test]
    fn measure_realistic_pages() {
        let menu = (0..60)
            .map(|i| format!("<li><a href='/s{i}'>Section {i}</a></li>"))
            .collect::<String>();
        let footer = (0..40)
            .map(|i| format!("<li><a href='/f{i}'>Footer link {i}</a></li>"))
            .collect::<String>();
        let article: String = (0..14)
            .map(|i| format!("<p>{}</p>", long_para(&format!("Topic {i}"))))
            .collect();
        let news = format!(
            "<html><head><title>News</title><script>{}</script><style>{}</style></head><body>\
             <div class='cookie'>We use cookies. Accept all</div><header><ul>{menu}</ul></header>\
             <div class='wrap'><h1>Big story</h1>{article}</div><aside><ul>{menu}</ul></aside>\
             <footer><ul>{footer}</ul></footer></body></html>",
            "var a=1;".repeat(500),
            "p{color:red}".repeat(300)
        );
        let shop = format!(
            "<html><head><title>Store</title></head><body><div><ul>{menu}</ul></div>\
             <main><h1>Phones</h1><p>The iPhone 17 price is 799 dollars with free delivery.</p>{article}</main>\
             <div><ul>{footer}</ul></div></body></html>"
        );
        let wiki = format!(
            "<html><body><div role='navigation'><ul>{menu}</ul></div><h1>Wiki</h1>{article}\
             <div><ul>{footer}</ul></div></body></html>"
        );
        for (name, html) in [("news", news), ("shop", shop), ("wiki", wiki)] {
            let before = render(html.as_bytes()).unwrap().chars().count();
            let clean = html_to_clean_text(html.as_bytes()).unwrap();
            let focused = apply_focus(&clean, "iPhone 17 price", 3000);
            println!(
                "{name}: before={before} cleaned={} focused={}",
                clean.chars().count(),
                focused.chars().count()
            );
            assert!(clean.chars().count() < before);
        }
    }

    #[test]
    fn links_are_absolute_deduplicated_and_ranked_by_focus() {
        let base = reqwest::Url::parse("https://example.com/news/index.html#top").unwrap();
        let html = br##"<html><head><script>var a='<a href="/js">JS</a>';</script></head><body>
            <a href="/about">About&nbsp;us</a>
            <a href='story-1.html'><b>First</b> story</a>
            <a href="#top">Back to top</a>
            <a href="javascript:void(0)">Click</a>
            <a href="mailto:x@example.com">Mail</a>
            <a href="/about">About again</a>
            <a href="https://other.org/a?x=1&amp;y=2">Kanji lessons</a>
            <a href="/img"><img src="i.png"></a>
            </body></html>"##;
        let links = page_links(html, &base, None);
        assert_eq!(
            links,
            vec![
                (
                    "About us".to_owned(),
                    "https://example.com/about".to_owned()
                ),
                (
                    "First story".to_owned(),
                    "https://example.com/news/story-1.html".to_owned()
                ),
                (
                    "Kanji lessons".to_owned(),
                    "https://other.org/a?x=1&y=2".to_owned()
                ),
            ]
        );
        let focused = page_links(html, &base, Some("kanji"));
        assert_eq!(focused[0].0, "Kanji lessons");
        assert_eq!(focused.len(), 3);
        let listed = format_links(&links);
        assert!(
            listed.contains("1. About us — https://example.com/about"),
            "{listed}"
        );
        assert!(format_links(&[]).contains("no links"));
    }

    #[test]
    fn links_are_capped() {
        let base = reqwest::Url::parse("https://example.com/").unwrap();
        let html: String = (0..100)
            .map(|i| format!("<a href='/p{i}'>Page {i}</a>"))
            .collect();
        assert_eq!(page_links(html.as_bytes(), &base, None).len(), MAX_LINKS);
    }
}
