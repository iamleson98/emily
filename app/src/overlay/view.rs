//! The overlay's window content: the orb and the text card, drawn with gpui.
//!
//! The view is deliberately dull. It holds the model's latest [`Frame`] and the latest [`Look`]
//! (the picture at one moment) and draws them; every decision lives in the pure modules
//! ([`card_view`], [`orb`], [`anim`]). It never asks for another frame: the [`Overlay`] gives it
//! a new look when the picture changes.
//!
//! [`Overlay`]: super::Overlay
//! [`anim`]: super::anim

use gpui_kit::prelude::*;
use gpui_kit::{
    BorderStyle, Bounds, BoxShadow, Context, Corners, Font, FontFallbacks, FontWeight, Hsla,
    PathBuilder, Pixels, Point, Rgba, Role, ScrollHandle, SharedString, Window, WindowAppearance,
    canvas, div, font, linear_color_stop, linear_gradient, point, px, quad, relative, size,
};

use super::anim::Look;
use super::card_view::{self, CardPlan, Heard};
use super::geometry::{ORB_LEFT, ORB_SIZE, ORB_TOP};
use super::labels;
use super::orb::{Shape, scene};
use super::palette::Palette;
use super::protocol::Frame;
use crate::orchestrator::{Input, InputSender};

/// Families for Japanese and Chinese text, tried (in this order) for characters the system font
/// does not have. A family that is not installed is skipped. macOS finds a CJK font by itself,
/// but it picks by the user's language, and the Japanese tutor needs the Japanese shapes.
const CJK_FAMILIES: [&str; 4] = [
    "Hiragino Sans",
    "Yu Gothic UI",
    "Meiryo UI",
    "Microsoft YaHei UI",
];

/// The text font: the system UI font, with [`CJK_FAMILIES`] behind it.
fn text_font() -> Font {
    let mut f = font(".SystemUIFont");
    f.fallbacks = Some(FontFallbacks::from_fonts(
        CJK_FAMILIES.iter().map(|s| (*s).to_owned()).collect(),
    ));
    f
}

/// The space the card keeps clear above itself, so its shadow is not cut off.
const CARD_TOP: f32 = 6.0;
/// A short card is centred on the orb: the band it is centred in, minus [`CARD_TOP`].
const CARD_BAND: f32 = 116.0;
/// The card is never wider than this.
const CARD_MAX_WIDTH: f32 = 270.0;
/// The card is never taller than this: the window, minus the air above and the room its shadow
/// needs below (10 pt offset and 30 pt blur).
const CARD_MAX_HEIGHT: f32 = super::geometry::WINDOW_SIZE.1 as f32 - CARD_TOP - 40.0;
/// Text sizes, in points.
const TEXT_SIZE: f32 = 15.0;
const SMALL_SIZE: f32 = 12.5;
/// The sentence being spoken shows at most eight lines (of the 14 pt, 1.4 line-height the page
/// measured them in) before it scrolls.
const SENTENCE_MAX_HEIGHT: f32 = 8.0 * 1.4 * 14.0;
/// The previous sentence shows at most two lines.
const PREVIOUS_MAX_HEIGHT: f32 = 2.0 * 1.35 * SMALL_SIZE;

/// The overlay's window content.
pub struct OverlayView {
    frame: Frame,
    look: Look,
    scroll: ScrollHandle,
    inputs: InputSender,
    /// What the assistant is called (`agent.name`), for the screen-reader labels.
    name: String,
    /// The labels, made when the frame changes (not on every redraw).
    orb_label: SharedString,
    card_label: Option<SharedString>,
}

impl OverlayView {
    /// A view showing `frame` at `look`. Clicks on the orb go to `inputs`.
    pub fn new(
        frame: Frame,
        look: Look,
        inputs: InputSender,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // Light and dark are read when drawing; just draw again when the system switches.
        cx.observe_window_appearance(window, |_, _, cx| cx.notify())
            .detach();
        let mut view = Self {
            frame,
            look,
            scroll: ScrollHandle::new(),
            inputs,
            name,
            orb_label: SharedString::default(),
            card_label: None,
        };
        view.make_labels();
        view
    }

    /// Show another frame.
    pub fn set_frame(&mut self, frame: Frame) {
        self.frame = frame;
        self.make_labels();
    }

    /// The assistant was renamed (after a config reload).
    pub fn set_name(&mut self, name: String) {
        if self.name != name {
            self.name = name;
            self.make_labels();
        }
    }

    /// Words for screen readers. Made once per frame: a frame carries a whole sentence, so the
    /// reader hears it once, not as it is drawn.
    fn make_labels(&mut self) {
        self.orb_label = labels::orb_label(&self.frame, &self.name).into();
        self.card_label = labels::card_label(&self.frame).map(Into::into);
    }

    /// Show another moment of the animation.
    pub fn set_look(&mut self, look: Look) {
        self.look = look;
    }

    /// Is the sentence taller than the room it has (so it scrolls)? Known once it has been laid
    /// out.
    pub fn overflows(&self) -> bool {
        self.scroll.max_offset().y > px(1.0)
    }

    /// A click on the orb: stop the conversation if there is one, start one if not.
    fn clicked(&self) {
        self.inputs.send(if self.frame.active {
            Input::Cancel
        } else {
            Input::Toggle
        });
    }

    /// The orb, with room around it for its glow and ripples.
    fn orb(&self, palette: &Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let shapes = scene(&self.look.orb, palette);
        div()
            .id("orb")
            .role(Role::Button)
            .aria_label(self.orb_label.clone())
            .mt(px(ORB_TOP as f32))
            .size(px(ORB_SIZE as f32))
            .flex_none()
            .rounded_full()
            .cursor_pointer()
            .on_click(cx.listener(|this, _, _, _| this.clicked()))
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, _| paint_shapes(&shapes, bounds.center(), window),
                )
                .size_full(),
            )
    }

    /// What was heard, in quotes, with a "?" when the recogniser was unsure.
    fn heard(heard: &Heard, palette: &Palette) -> impl IntoElement {
        div()
            .flex_none()
            .flex()
            .items_center()
            .mb(px(3.0))
            .text_size(px(SMALL_SIZE))
            .text_color(palette.ink_dim)
            .child(
                // A long transcript is shortened to two lines; it is not what is read out.
                div()
                    .min_w_0()
                    .italic()
                    .line_clamp(2)
                    .child(heard.quote.clone()),
            )
            .when(heard.unsure, |row| {
                row.child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(15.0))
                        .ml(px(6.0))
                        .rounded_full()
                        .bg(palette.badge)
                        .text_size(px(10.0))
                        .line_height(px(15.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("?"),
                )
            })
    }

    /// The text card.
    fn card(&mut self, plan: &CardPlan<'_>, palette: &Palette) -> impl IntoElement + use<> {
        let look = &self.look;
        // The sentence glides from its first line to its last while it is read out.
        let max = self.scroll.max_offset().y;
        self.scroll
            .set_offset(point(px(0.0), -(max * look.scroll.clamp(0.0, 1.0))));
        let dim = |on: bool| if on { palette.ink_dim } else { palette.ink };

        let shadows = vec![
            BoxShadow::new(px(0.0), px(10.0), palette.shadow.into()).blur_radius(px(30.0)),
            BoxShadow::new(
                px(0.0),
                px(1.0),
                Rgba {
                    r: 0.0,
                    g: 0.0,
                    b: 0.0,
                    a: 0.12,
                }
                .into(),
            )
            .blur_radius(px(3.0)),
        ];

        let mut card = div()
            .flex()
            .flex_col()
            .min_w_0()
            .max_w(px(CARD_MAX_WIDTH))
            .max_h(px(CARD_MAX_HEIGHT))
            .pt(px(11.0))
            .pr(px(16.0))
            .pb(px(12.0))
            .pl(px(16.0))
            .rounded(px(18.0))
            .bg(palette.card)
            .border_1()
            .border_color(palette.card_line)
            .shadow(shadows)
            .text_color(palette.ink)
            .relative()
            .left(px(-look.card_shift))
            .opacity(look.card_alpha);
        if let Some(heard) = &plan.heard {
            card = card.child(Self::heard(heard, palette));
        }
        if let Some(plugin) = &plan.plugin {
            card = card.child(card_view::plugin_card(plugin, palette));
        }
        if let Some(previous) = plan.previous {
            // A long previous sentence shows its end: it sits at the bottom of its box.
            card = card.child(
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .justify_end()
                    .max_h(px(PREVIOUS_MAX_HEIGHT))
                    .overflow_hidden()
                    .mb(px(3.0))
                    .text_size(px(SMALL_SIZE))
                    .line_height(relative(1.35))
                    .font_weight(FontWeight(450.0))
                    .text_color(palette.ink_dim)
                    .opacity(0.6)
                    .child(div().flex_none().child(previous.to_owned())),
            );
        }
        let sentence = div().id("sentence");
        // A screen reader announces the line as it changes.
        let sentence = match self.card_label.clone() {
            Some(label) => sentence.role(Role::Status).aria_label(label),
            None => sentence,
        };
        card.child(
            sentence
                .min_h_0()
                .max_h(px(SENTENCE_MAX_HEIGHT))
                .overflow_y_scroll()
                .track_scroll(&self.scroll)
                .child(
                    div()
                        .relative()
                        .top(px(look.text_rise))
                        .opacity(look.text_alpha)
                        .text_size(px(TEXT_SIZE))
                        .font_weight(if plan.status {
                            FontWeight(450.0)
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(dim(plan.dim))
                        .child(plan.text.to_owned()),
                ),
        )
    }
}

impl Render for OverlayView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let root = div().size_full();
        // Nothing to paint while it is faded out.
        if self.look.alpha <= 0.0 {
            return root;
        }
        let palette = Palette::new(is_dark(window.appearance()));
        let frame = self.frame.clone();
        let plan = card_view::plan(&frame);
        let orb = self.orb(&palette, cx);
        let card = self.card(&plan, &palette);
        root.font(text_font())
            .text_size(px(14.0))
            .line_height(relative(1.4))
            .text_color(palette.ink)
            .child(
                div()
                    .absolute()
                    .top(px(self.look.rise))
                    .left_0()
                    .size_full()
                    .flex()
                    .items_start()
                    .gap(px(14.0))
                    .pl(px(ORB_LEFT as f32))
                    .pr(px(14.0))
                    .opacity(self.look.alpha)
                    .child(orb)
                    .child(
                        div()
                            .min_w_0()
                            .mt(px(CARD_TOP))
                            .min_h(px(CARD_BAND - CARD_TOP))
                            .flex()
                            .items_center()
                            .child(card),
                    ),
            )
    }
}

// ---------------------------------------------------------------------------------------------
// Painting the orb's shapes.

fn hsla(c: Rgba) -> Hsla {
    c.into()
}

fn at(centre: Point<Pixels>, p: (f32, f32)) -> Point<Pixels> {
    point(centre.x + px(p.0), centre.y + px(p.1))
}

fn disc_bounds(centre: Point<Pixels>, radius: f32) -> Bounds<Pixels> {
    Bounds::centered_at(centre, size(px(2.0 * radius), px(2.0 * radius)))
}

/// Paint `shapes` (in order) around `centre`.
fn paint_shapes(shapes: &[Shape], centre: Point<Pixels>, window: &mut Window) {
    for shape in shapes {
        match shape {
            Shape::Blurred {
                radius,
                offset,
                blur,
                color,
            } => {
                let shadow =
                    BoxShadow::new(px(offset.0), px(offset.1), hsla(*color)).blur_radius(px(*blur));
                window.paint_drop_shadows(
                    disc_bounds(centre, *radius),
                    Corners::all(px(*radius)),
                    &[shadow],
                );
            }
            Shape::Disc {
                radius,
                angle,
                from,
                to,
            } => {
                let background = linear_gradient(
                    *angle,
                    linear_color_stop(hsla(*from), 0.0),
                    linear_color_stop(hsla(*to), 1.0),
                );
                window.paint_quad(quad(
                    disc_bounds(centre, *radius),
                    Corners::all(px(*radius)),
                    background,
                    px(0.0),
                    gpui_kit::transparent_black(),
                    BorderStyle::default(),
                ));
            }
            Shape::Ring {
                radius,
                width,
                color,
            } => {
                window.paint_quad(quad(
                    disc_bounds(centre, *radius),
                    Corners::all(px(*radius)),
                    gpui_kit::transparent_black(),
                    px(*width),
                    hsla(*color),
                    BorderStyle::default(),
                ));
            }
            Shape::Polygon { points, color } => {
                let mut path = PathBuilder::fill();
                for (i, p) in points.iter().enumerate() {
                    if i == 0 {
                        path.move_to(at(centre, *p));
                    } else {
                        path.line_to(at(centre, *p));
                    }
                }
                path.close();
                if let Ok(path) = path.build() {
                    window.paint_path(path, hsla(*color));
                }
            }
        }
    }
}

/// Is the window in a dark appearance?
fn is_dark(appearance: WindowAppearance) -> bool {
    matches!(
        appearance,
        WindowAppearance::Dark | WindowAppearance::VibrantDark
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn japanese_has_its_own_families_and_the_system_font_comes_first() {
        let f = text_font();
        assert_eq!(&*f.family, ".SystemUIFont");
        let list = f.fallbacks.expect("fallbacks");
        assert!(list.fallback_list().iter().any(|s| s == "Hiragino Sans"));
        assert!(list.fallback_list().iter().any(|s| s == "Yu Gothic UI"));
    }

    #[test]
    fn the_card_fits_the_window() {
        // Its top margin, its own height and the room for its shadow add up to the window.
        assert_eq!(CARD_TOP + CARD_MAX_HEIGHT + 40.0, 320.0);
        // The orb, the gap and the card fit the width.
        assert!(
            ORB_LEFT as f32 + ORB_SIZE as f32 + 14.0 + CARD_MAX_WIDTH + 14.0
                <= super::super::geometry::WINDOW_SIZE.0 as f32
        );
        // The previous sentence's two lines, and the eight lines of the sentence.
        assert!((PREVIOUS_MAX_HEIGHT - 33.75).abs() < 1e-3);
        assert!((SENTENCE_MAX_HEIGHT - 156.8).abs() < 1e-3);
    }

    #[test]
    fn light_and_dark_follow_the_window() {
        assert!(is_dark(WindowAppearance::Dark));
        assert!(is_dark(WindowAppearance::VibrantDark));
        assert!(!is_dark(WindowAppearance::Light));
        assert!(!is_dark(WindowAppearance::VibrantLight));
    }
}
