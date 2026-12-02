//! The text card: what it shows (pure, tested) and how a plugin's card is laid out in gpui.
//!
//! The card holds, from top to bottom: what the recogniser heard, a plugin's card (title, rows of
//! text with optional readings above them, a credit line), the previous sentence faded, and the
//! sentence being spoken. [`plan`] decides which of those are shown and how they are worded;
//! [`plugin_card`] draws the plugin's part, since gpui has no `<ruby>`: each segment is a small
//! column with its reading above it, and every column reserves the same room for the reading so
//! the text of all segments sits on one line. A card may also lead with a "hero" line of big
//! glyphs (a kana to learn) and end with a row of progress dots.

use emily_plugin::{Card, Segment, Tone};
use gpui_kit::{Div, FontWeight, IntoElement, ParentElement, Rgba, Styled, div, px};

use super::palette::Palette;
use super::protocol::{Frame, Orb, TextKind};

/// Type sizes and spacing of a plugin's card, in points (the page's `#plugin` rules).
pub const TITLE_SIZE: f32 = 11.0;
/// Row text.
pub const ROW_SIZE: f32 = 17.0;
/// The reading above a segment.
pub const RUBY_SIZE: f32 = 9.0;
/// The credit line.
pub const FOOTER_SIZE: f32 = 10.0;
/// A row's height (17 pt text at a line height of 1.9).
pub const ROW_HEIGHT: f32 = 32.3;
/// The room reserved above every segment for its reading.
pub const RUBY_ROOM: f32 = 11.0;
/// A hero glyph (a kana the learner must see before reading anything).
pub const HERO_SIZE: f32 = 56.0;
/// The line height of a hero glyph.
pub const HERO_HEIGHT: f32 = 62.0;
/// The caption (romaji) under a hero glyph.
pub const CAPTION_SIZE: f32 = 11.0;
/// The arrow between two hero glyphs.
pub const ARROW_SIZE: f32 = 24.0;
/// A progress dot's diameter.
pub const DOT_SIZE: f32 = 7.0;
/// The plugin card never grows taller than this (a hero card is about 160 pt).
pub const PLUGIN_MAX_HEIGHT: f32 = 190.0;

/// One piece of a row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// The text.
    pub text: String,
    /// The reading shown above it.
    pub ruby: Option<String>,
    /// Its colour role.
    pub tone: Tone,
}

/// One big glyph of the hero line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeroGlyph {
    /// The character.
    pub text: String,
    /// The small line under it.
    pub caption: Option<String>,
    /// Its colour role.
    pub tone: Tone,
}

/// A plugin's card, ready to draw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginPlan {
    /// The heading, in capitals.
    pub title: Option<String>,
    /// The big glyphs above the rows (empty for a plain card).
    pub hero: Vec<HeroGlyph>,
    /// An arrow between the hero glyphs.
    pub hero_arrow: bool,
    /// The rows of pieces.
    pub rows: Vec<Vec<Item>>,
    /// The progress dots, one colour role each.
    pub dots: Vec<Tone>,
    /// The credit line.
    pub footer: Option<String>,
}

/// What the recogniser heard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heard {
    /// The words in curly quotes.
    pub quote: String,
    /// The recogniser was unsure: show the "?" badge.
    pub unsure: bool,
}

/// What the card shows for one frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardPlan<'a> {
    /// What was heard.
    pub heard: Option<Heard>,
    /// The plugin's card.
    pub plugin: Option<PluginPlan>,
    /// The sentence before this one, faded.
    pub previous: Option<&'a str>,
    /// The main line.
    pub text: &'a str,
    /// The main line is dimmed.
    pub dim: bool,
    /// The main line is a status ("Thinking…"): slightly lighter weight, too.
    pub status: bool,
}

/// Merge neighbours that look the same: consecutive pieces without a reading and with the same
/// tone become one, so plain text wraps as text and a sentence is not a pile of boxes. Empty
/// pieces vanish.
pub fn group_row(row: &[Segment]) -> Vec<Item> {
    let mut items: Vec<Item> = Vec::new();
    for segment in row {
        let ruby = segment.ruby.clone().filter(|r| !r.is_empty());
        if segment.text.is_empty() && ruby.is_none() {
            continue;
        }
        match (items.last_mut(), &ruby) {
            (Some(last), None) if last.ruby.is_none() && last.tone == segment.tone => {
                last.text.push_str(&segment.text);
            }
            _ => items.push(Item {
                text: segment.text.clone(),
                ruby,
                tone: segment.tone,
            }),
        }
    }
    items
}

/// A plugin's card as it is drawn.
pub fn plugin_plan(card: &Card) -> PluginPlan {
    PluginPlan {
        title: Some(card.title.to_uppercase()).filter(|t| !t.is_empty()),
        hero: card
            .hero
            .iter()
            .filter(|g| !g.text.is_empty())
            .map(|g| HeroGlyph {
                text: g.text.clone(),
                caption: g.caption.clone().filter(|c| !c.is_empty()),
                tone: g.tone,
            })
            .collect(),
        hero_arrow: card.hero_arrow,
        dots: card.dots.clone(),
        rows: card
            .rows
            .iter()
            .map(|row| group_row(row))
            .filter(|row| !row.is_empty())
            .collect(),
        footer: card.footer.clone().filter(|f| !f.is_empty()),
    }
}

/// Does the card have anything to show?
pub fn has_content(frame: &Frame) -> bool {
    !frame.text.is_empty()
        || frame.heard.as_deref().is_some_and(|h| !h.is_empty())
        || frame.card.is_some()
}

/// Is the main line dimmed? Status lines are, and so is everything while the orb waits or fades.
pub fn text_is_dim(frame: &Frame) -> bool {
    frame.kind == TextKind::Status || matches!(frame.orb, Orb::FollowUp | Orb::Idle)
}

/// What the card shows for `frame`.
pub fn plan(frame: &Frame) -> CardPlan<'_> {
    CardPlan {
        heard: frame
            .heard
            .as_deref()
            .filter(|h| !h.is_empty())
            .map(|h| Heard {
                quote: format!("\u{201c}{h}\u{201d}"),
                unsure: frame.low_confidence,
            }),
        plugin: frame.card.as_ref().map(plugin_plan),
        // The faded sentence belongs to a reply; a message never has one.
        previous: frame
            .previous
            .as_deref()
            .filter(|p| !p.is_empty() && frame.kind == TextKind::Reply),
        text: &frame.text,
        dim: text_is_dim(frame),
        status: frame.kind == TextKind::Status,
    }
}

/// The colour of a piece of a row.
pub fn tone_color(tone: Tone, palette: &Palette) -> Rgba {
    match tone {
        Tone::Normal => palette.ink,
        Tone::Dim => palette.ink_dim,
        Tone::Good => palette.good,
        Tone::Warn => palette.caution,
        Tone::Bad => palette.bad,
        Tone::Accent => palette.accent,
    }
}

/// One piece of a row: its reading, small and dim, above its text.
fn item_view(item: &Item, palette: &Palette) -> Div {
    div()
        .flex()
        .flex_col()
        .min_w_0()
        .child(
            div()
                .h(px(RUBY_ROOM))
                .text_size(px(RUBY_SIZE))
                .line_height(px(RUBY_ROOM))
                .font_weight(FontWeight(450.0))
                .text_color(palette.ink_dim)
                .children(item.ruby.clone()),
        )
        .child(
            div()
                .text_color(tone_color(item.tone, palette))
                .line_height(px(ROW_HEIGHT - RUBY_ROOM))
                .child(item.text.clone()),
        )
}

/// The hero line: big glyphs side by side, each with its caption under it.
fn hero_view(plan: &PluginPlan, palette: &Palette) -> Div {
    let mut line = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(14.0))
        .mb(px(2.0));
    for (i, glyph) in plan.hero.iter().enumerate() {
        if i > 0 && plan.hero_arrow {
            line = line.child(
                div()
                    .text_size(px(ARROW_SIZE))
                    .text_color(palette.ink_dim)
                    .child("\u{2192}"),
            );
        }
        line = line.child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .child(
                    div()
                        .text_size(px(HERO_SIZE))
                        .line_height(px(HERO_HEIGHT))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(tone_color(glyph.tone, palette))
                        .child(glyph.text.clone()),
                )
                .child(
                    div()
                        .h(px(CAPTION_SIZE * 1.4))
                        .text_size(px(CAPTION_SIZE))
                        .line_height(px(CAPTION_SIZE * 1.4))
                        .text_color(palette.ink_dim)
                        .children(glyph.caption.clone()),
                ),
        );
    }
    line
}

/// The progress dots: one small circle per item.
fn dots_view(dots: &[Tone], palette: &Palette) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .children(dots.iter().map(|&tone| {
            let mut colour = tone_color(tone, palette);
            if tone == Tone::Dim {
                colour.a *= 0.5;
            }
            div()
                .w(px(DOT_SIZE))
                .h(px(DOT_SIZE))
                .rounded(px(DOT_SIZE / 2.0))
                .bg(colour)
        }))
}

/// A plugin's card: title, hero glyphs, rows, dots and credit line, closed off by a thin line
/// underneath.
pub fn plugin_card(plan: &PluginPlan, palette: &Palette) -> impl IntoElement {
    let mut card = div()
        .min_h_0()
        .max_h(px(PLUGIN_MAX_HEIGHT))
        .overflow_hidden()
        .mb(px(7.0))
        .pb(px(7.0))
        .border_b_1()
        .border_color(palette.card_line);
    if let Some(title) = &plan.title {
        card = card.child(
            div()
                .mb(px(3.0))
                .text_size(px(TITLE_SIZE))
                .line_height(px(TITLE_SIZE * 1.4))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette.ink_dim)
                .child(title.clone()),
        );
    }
    if !plan.hero.is_empty() {
        card = card.child(hero_view(plan, palette));
    }
    for row in &plan.rows {
        card = card.child(
            div()
                .flex()
                .flex_wrap()
                .items_start()
                .min_h(px(ROW_HEIGHT))
                .text_size(px(ROW_SIZE))
                .font_weight(FontWeight::MEDIUM)
                .children(row.iter().map(|item| item_view(item, palette))),
        );
    }
    if plan.footer.is_some() || !plan.dots.is_empty() {
        let mut dim = palette.ink_dim;
        dim.a *= 0.8;
        let mut foot = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .mt(px(2.0))
            .text_size(px(FOOTER_SIZE))
            .line_height(px(FOOTER_SIZE * 1.4))
            .text_color(dim);
        if !plan.dots.is_empty() {
            foot = foot.child(dots_view(&plan.dots, palette));
        }
        card = card.child(foot.children(plan.footer.clone()));
    }
    card
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(text: &str, ruby: Option<&str>, tone: Tone) -> Segment {
        Segment {
            text: text.into(),
            ruby: ruby.map(Into::into),
            tone,
        }
    }

    fn frame() -> Frame {
        Frame {
            orb: Orb::Speaking,
            visible: true,
            active: true,
            heard: Some("what's the weather".into()),
            low_confidence: false,
            previous: Some("Good morning.".into()),
            text: "It is sunny.".into(),
            kind: TextKind::Reply,
            card: None,
        }
    }

    #[test]
    fn plain_neighbours_become_one_piece() {
        let row = [
            seg("今日は", None, Tone::Normal),
            seg("いい", None, Tone::Normal),
            seg("天気", Some("てんき"), Tone::Normal),
            seg("です", None, Tone::Normal),
            seg("ね", None, Tone::Good),
        ];
        assert_eq!(
            group_row(&row),
            vec![
                Item {
                    text: "今日はいい".into(),
                    ruby: None,
                    tone: Tone::Normal
                },
                Item {
                    text: "天気".into(),
                    ruby: Some("てんき".into()),
                    tone: Tone::Normal
                },
                Item {
                    text: "です".into(),
                    ruby: None,
                    tone: Tone::Normal
                },
                Item {
                    text: "ね".into(),
                    ruby: None,
                    tone: Tone::Good
                },
            ]
        );
    }

    #[test]
    fn pieces_with_a_reading_are_never_merged() {
        let row = [
            seg("元気", Some("げんき"), Tone::Good),
            seg("元気", Some("げんき"), Tone::Good),
        ];
        assert_eq!(group_row(&row).len(), 2);
    }

    #[test]
    fn empty_pieces_and_empty_readings_vanish() {
        let row = [
            seg("", None, Tone::Normal),
            seg("a", Some(""), Tone::Normal),
            seg("", Some(""), Tone::Dim),
            seg("b", None, Tone::Normal),
        ];
        let items = group_row(&row);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].text, "ab");
        assert_eq!(items[0].ruby, None);
        // A reading with no text still takes its place (it is the text that is missing).
        assert_eq!(group_row(&[seg("", Some("よ"), Tone::Normal)]).len(), 1);
        assert!(group_row(&[]).is_empty());
    }

    #[test]
    fn a_card_drops_what_is_empty_and_capitalises_the_title() {
        let card = Card {
            title: "Repeat".into(),
            rows: vec![
                vec![seg("元気", Some("げんき"), Tone::Good)],
                vec![],
                vec![seg("", None, Tone::Normal)],
            ],
            footer: Some(String::new()),
            ..Card::default()
        };
        let plan = plugin_plan(&card);
        assert_eq!(plan.title.as_deref(), Some("REPEAT"));
        assert_eq!(plan.rows.len(), 1);
        assert_eq!(plan.footer, None);
        let bare = plugin_plan(&Card::default());
        assert_eq!((bare.title, bare.rows.len(), bare.footer), (None, 0, None));
        let credit = plugin_plan(&Card {
            footer: Some("VOICEVOX:No.7".into()),
            ..Card::default()
        });
        assert_eq!(credit.footer.as_deref(), Some("VOICEVOX:No.7"));
    }

    #[test]
    fn a_hero_card_keeps_its_glyphs_captions_and_dots() {
        let card = Card {
            title: "New kana".into(),
            hero: vec![
                emily_plugin::Glyph {
                    text: "か".into(),
                    caption: Some("ka".into()),
                    tone: Tone::Normal,
                },
                emily_plugin::Glyph {
                    text: String::new(),
                    caption: None,
                    tone: Tone::Normal,
                },
                emily_plugin::Glyph {
                    text: "が".into(),
                    caption: Some(String::new()),
                    tone: Tone::Accent,
                },
            ],
            hero_arrow: true,
            dots: vec![Tone::Good, Tone::Bad, Tone::Dim],
            ..Card::default()
        };
        let plan = plugin_plan(&card);
        // An empty glyph vanishes and an empty caption is no caption.
        assert_eq!(plan.hero.len(), 2);
        assert_eq!(plan.hero[0].caption.as_deref(), Some("ka"));
        assert_eq!(plan.hero[1].caption, None);
        assert!(plan.hero_arrow);
        assert_eq!(plan.dots, [Tone::Good, Tone::Bad, Tone::Dim]);
        // A card without a hero keeps the plain layout.
        let plain = plugin_plan(&Card::default());
        assert!(plain.hero.is_empty() && plain.dots.is_empty() && !plain.hero_arrow);
    }

    #[test]
    fn a_hero_card_fits_in_the_card() {
        // Title, hero with caption, a hint that wraps to two lines, dots and footer, padding.
        let height = TITLE_SIZE * 1.4
            + 3.0
            + HERO_HEIGHT
            + CAPTION_SIZE * 1.4
            + 2.0
            + RUBY_ROOM
            + 2.0 * (ROW_HEIGHT - RUBY_ROOM)
            + FOOTER_SIZE * 1.4
            + 2.0
            + 7.0;
        assert!(height < PLUGIN_MAX_HEIGHT, "{height}");
        const { assert!(HERO_HEIGHT >= HERO_SIZE) };
    }

    #[test]
    fn what_was_heard_is_quoted_and_marked_when_unsure() {
        let mut f = frame();
        let p = plan(&f);
        assert_eq!(
            p.heard,
            Some(Heard {
                quote: "\u{201c}what's the weather\u{201d}".into(),
                unsure: false
            })
        );
        f.low_confidence = true;
        assert!(plan(&f).heard.is_some_and(|h| h.unsure));
        f.heard = None;
        assert_eq!(plan(&f).heard, None);
        f.heard = Some(String::new());
        assert_eq!(plan(&f).heard, None);
    }

    #[test]
    fn the_previous_sentence_belongs_to_replies_only() {
        let mut f = frame();
        assert_eq!(plan(&f).previous, Some("Good morning."));
        f.kind = TextKind::Notice;
        assert_eq!(plan(&f).previous, None);
        f.kind = TextKind::Reply;
        f.previous = Some(String::new());
        assert_eq!(plan(&f).previous, None);
    }

    #[test]
    fn status_text_and_a_waiting_orb_are_dim() {
        let mut f = frame();
        assert!(!plan(&f).dim);
        f.orb = Orb::FollowUp;
        assert!(plan(&f).dim);
        f.orb = Orb::Idle;
        assert!(plan(&f).dim);
        f.orb = Orb::Thinking;
        f.kind = TextKind::Status;
        let p = plan(&f);
        assert!(p.dim && p.status);
        f.kind = TextKind::Notice;
        assert!(!plan(&f).dim);
    }

    #[test]
    fn the_card_has_content_when_anything_is_to_be_shown() {
        let mut f = Frame::hidden();
        assert!(!has_content(&f));
        f.text = "Hi".into();
        assert!(has_content(&f));
        f.text.clear();
        f.heard = Some("hello".into());
        assert!(has_content(&f));
        f.heard = Some(String::new());
        assert!(!has_content(&f));
        f.card = Some(Card::default());
        assert!(has_content(&f));
    }

    #[test]
    fn tones_have_their_own_colours() {
        let p = Palette::new(false);
        assert_eq!(tone_color(Tone::Normal, &p), p.ink);
        assert_eq!(tone_color(Tone::Dim, &p), p.ink_dim);
        assert_eq!(tone_color(Tone::Good, &p), p.good);
        assert_eq!(tone_color(Tone::Warn, &p), p.caution);
        assert_eq!(tone_color(Tone::Bad, &p), p.bad);
        assert_eq!(tone_color(Tone::Accent, &p), p.accent);
        let all = [
            Tone::Normal,
            Tone::Dim,
            Tone::Good,
            Tone::Warn,
            Tone::Bad,
            Tone::Accent,
        ];
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert_ne!(tone_color(*a, &p), tone_color(*b, &p), "{a:?} {b:?}");
            }
        }
    }

    #[test]
    fn a_segment_column_is_as_tall_as_a_row() {
        assert!((RUBY_ROOM + (ROW_HEIGHT - RUBY_ROOM) - ROW_HEIGHT).abs() < 1e-6);
        // 17 pt text at a line height of 1.9.
        assert!((ROW_SIZE * 1.9 - ROW_HEIGHT).abs() < 0.01);
        // The reading fits in the room above the text.
        const { assert!(RUBY_SIZE * 1.2 <= RUBY_ROOM) };
    }
}
