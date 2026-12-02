//! The one built-in look of everything Emily makes: colours and fonts for spreadsheets and Word
//! files, and the print stylesheets of `make_pdf`. The model gives content; code gives style.

// ---- Spreadsheets and Word files ----

/// Main accent colour (dark blue), as `RRGGBB`.
pub const ACCENT: u32 = 0x1F4E79;
/// Colour of the second-level headings, as `RRGGBB`.
pub const ACCENT_SOFT: u32 = 0x2E75B6;
/// Light fill behind table header rows in Word, `RRGGBB` text.
pub const TABLE_HEADER_FILL: &str = "D9E2F3";
/// Table borders in Word.
pub const TABLE_BORDER: &str = "8EAADB";
/// Grey of quotes and small print.
pub const MUTED: &str = "595959";
/// The font of Word files: on every Mac and Windows PC (Calibri is only there with Office, and a
/// renderer without it falls back to a serif font).
pub const BODY_FONT: &str = "Arial";
/// The font Word uses for Japanese, Chinese and Korean text.
pub const EAST_ASIA_FONT: &str = "Yu Gothic";
/// The font of code in Word files.
pub const CODE_FONT: &str = "Consolas";

// ---- PDF ----

/// A look for `make_pdf`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PdfStyle {
    /// A4 pages for reading: blue headings, banded tables.
    Report,
    /// A4, tight and compact.
    Cv,
    /// A4 with a serif body.
    Letter,
    /// 16:9 pages, one per `<section>`.
    Slides,
}

impl PdfStyle {
    /// The style named in a tool call (`None` when the name is not one of the four).
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name.trim().to_ascii_lowercase().as_str() {
            "report" => Self::Report,
            "cv" => Self::Cv,
            "letter" => Self::Letter,
            "slides" => Self::Slides,
            _ => return None,
        })
    }

    /// The print stylesheet of this style.
    pub fn css(self) -> &'static str {
        match self {
            Self::Report => REPORT_CSS,
            Self::Cv => CV_CSS,
            Self::Letter => LETTER_CSS,
            Self::Slides => SLIDES_CSS,
        }
    }
}

const REPORT_CSS: &str = "@page { size: A4; margin: 20mm } \
body { font-family: -apple-system, 'Helvetica Neue', Arial, sans-serif; font-size: 11pt; line-height: 1.45; color: #222 } \
h1 { font-size: 22pt; color: #1F4E79; margin: 0 0 6mm; border-bottom: 2px solid #1F4E79; padding-bottom: 2mm } \
h2 { font-size: 15pt; color: #1F4E79; margin: 8mm 0 3mm } \
h3 { font-size: 12pt; color: #2E75B6; margin: 5mm 0 2mm } \
p { margin: 0 0 3mm } ul, ol { margin: 0 0 3mm; padding-left: 7mm } \
table { border-collapse: collapse; width: 100%; margin: 3mm 0 5mm } \
th { background: #1F4E79; color: #fff; text-align: left } \
th, td { border: 1px solid #8EAADB; padding: 2mm 3mm; font-size: 10pt } \
tr:nth-child(even) td { background: #F2F6FB } \
blockquote { margin: 3mm 0; padding-left: 4mm; border-left: 3px solid #8EAADB; color: #595959 } \
code { font-family: Menlo, Consolas, monospace; font-size: 9.5pt; background: #F2F2F2; padding: 0 1mm } \
img { max-width: 100% } h1, h2, h3 { page-break-after: avoid } tr, img { page-break-inside: avoid }";

const CV_CSS: &str = "@page { size: A4; margin: 14mm } \
body { font-family: -apple-system, 'Helvetica Neue', Arial, sans-serif; font-size: 10pt; line-height: 1.35; color: #222 } \
h1 { font-size: 24pt; color: #1F4E79; margin: 0 0 1mm } \
h2 { font-size: 12pt; text-transform: uppercase; letter-spacing: 0.06em; color: #1F4E79; \
border-bottom: 1px solid #1F4E79; margin: 5mm 0 2mm; padding-bottom: 0.5mm } \
h3 { font-size: 10.5pt; margin: 2mm 0 0.5mm } \
p { margin: 0 0 1.5mm } ul { margin: 0 0 2mm; padding-left: 5mm } li { margin: 0 0 0.5mm } \
table { border-collapse: collapse; width: 100% } td, th { padding: 0.5mm 2mm 0.5mm 0; text-align: left; vertical-align: top } \
a { color: #1F4E79; text-decoration: none } h2, h3 { page-break-after: avoid } li, tr { page-break-inside: avoid }";

const LETTER_CSS: &str = "@page { size: A4; margin: 25mm 25mm 20mm } \
body { font-family: Georgia, 'Times New Roman', serif; font-size: 11pt; line-height: 1.5; color: #222 } \
h1, h2, h3 { font-family: -apple-system, 'Helvetica Neue', Arial, sans-serif; font-size: 12pt; margin: 0 0 3mm } \
p { margin: 0 0 4mm } ul, ol { margin: 0 0 4mm; padding-left: 7mm } \
.sender, .date, .address { margin: 0 0 4mm } .sender, .date { text-align: right }";

/// One page per `<section>`, 16:9 (13.333 x 7.5 inches), a title bar, big readable text.
const SLIDES_CSS: &str = "@page { size: 13.333in 7.5in; margin: 0 } \
html, body { margin: 0; padding: 0 } \
body { font-family: -apple-system, 'Helvetica Neue', Arial, sans-serif; color: #222 } \
section { box-sizing: border-box; width: 13.333in; height: 7.49in; padding: 0.7in 0.9in; \
page-break-after: always; break-after: page; overflow: hidden; background: #fff; border-top: 0.22in solid #1F4E79 } \
section:last-of-type { page-break-after: auto; break-after: auto } \
section h1 { font-size: 40pt; color: #1F4E79; margin: 0 0 0.3in } \
section h2 { font-size: 30pt; color: #1F4E79; margin: 0 0 0.3in } \
section h3 { font-size: 20pt; color: #2E75B6; margin: 0 0 0.15in } \
section p, section li { font-size: 20pt; line-height: 1.35; margin: 0 0 0.12in } \
section ul, section ol { padding-left: 0.4in; margin: 0 } \
section table { border-collapse: collapse; font-size: 16pt } \
section th { background: #1F4E79; color: #fff } section th, section td { border: 1px solid #8EAADB; padding: 0.08in 0.15in } \
section img { max-width: 100%; max-height: 4.8in }";

/// `html` with the stylesheet of `style` added: a `<style>` placed before the document's own
/// first `<style>` (so its own rules win), or at the start of the head, or at the very start.
pub fn with_theme(html: &str, style: PdfStyle) -> String {
    let tag = format!("<style>{}</style>", style.css());
    let lower = html.to_ascii_lowercase();
    let at = tag_start(&lower, "<style")
        .or_else(|| {
            tag_start(&lower, "<head").and_then(|h| lower[h..].find('>').map(|e| h + e + 1))
        })
        .unwrap_or_else(|| doctype_end(&lower));
    format!("{}{tag}{}", &html[..at], &html[at..])
}

/// Where the first tag named `open` (like `<head`) starts: `<header>` and `<styled>` are not it.
fn tag_start(lower: &str, open: &str) -> Option<usize> {
    lower.match_indices(open).map(|(i, _)| i).find(|i| {
        lower[i + open.len()..]
            .chars()
            .next()
            .is_some_and(|c| c == '>' || c == '/' || c.is_whitespace())
    })
}

/// Where a leading doctype ends (0 when there is none).
fn doctype_end(lower: &str) -> usize {
    let rest = lower.trim_start();
    let start = lower.len() - rest.len();
    if rest.starts_with("<!doctype") {
        rest.find('>').map_or(0, |i| start + i + 1)
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn style_names() {
        assert_eq!(PdfStyle::parse("Slides"), Some(PdfStyle::Slides));
        assert_eq!(PdfStyle::parse(" cv "), Some(PdfStyle::Cv));
        assert_eq!(PdfStyle::parse("fancy"), None);
    }

    #[test]
    fn the_theme_goes_before_the_documents_own_style() {
        let html = "<!doctype html><html><head><title>t</title><STYLE>h1{color:red}</STYLE></head><body><h1>x</h1></body></html>";
        let out = with_theme(html, PdfStyle::Report);
        let theme = out.find("@page { size: A4; margin: 20mm }").unwrap();
        let own = out.find("h1{color:red}").unwrap();
        assert!(theme < own);
        assert_eq!(out.matches("<style>").count(), 1); // theirs is upper case
        assert!(out.starts_with("<!doctype html><html><head><title>t</title><style>"));
    }

    #[test]
    fn the_theme_goes_in_the_head_or_at_the_start() {
        let a = with_theme(
            "<html><head><title>t</title></head><body>x</body></html>",
            PdfStyle::Cv,
        );
        assert!(a.starts_with("<html><head><style>"));
        let b = with_theme("<!DOCTYPE html><p>hi</p>", PdfStyle::Letter);
        assert!(b.starts_with("<!DOCTYPE html><style>"));
        assert!(b.ends_with("<p>hi</p>"));
        let c = with_theme("<section><h1>A</h1></section>", PdfStyle::Slides);
        assert!(c.starts_with("<style>@page { size: 13.333in 7.5in"));
        assert!(c.contains("section"));
    }

    #[test]
    fn header_and_styled_tags_are_not_the_head_or_a_style() {
        let out = with_theme("<header>x</header><p>y</p>", PdfStyle::Report);
        assert!(out.starts_with("<style>") && out.ends_with("<header>x</header><p>y</p>"));
        let out = with_theme(
            "<html><head ><title>t</title></head><body><styled>z</styled></body></html>",
            PdfStyle::Cv,
        );
        assert!(out.starts_with("<html><head ><style>"), "{out}");
    }

    #[test]
    fn every_style_sets_its_own_page() {
        for s in [
            PdfStyle::Report,
            PdfStyle::Cv,
            PdfStyle::Letter,
            PdfStyle::Slides,
        ] {
            assert!(s.css().starts_with("@page { size:"), "{s:?}");
        }
    }
}
