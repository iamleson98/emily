//! The Settings window, drawn with gpui.
//!
//! [`SettingsView`] is a thin layer: the state and every decision live in
//! [`SettingsModel`](super::settings_model::SettingsModel) (tested without a screen), the pages
//! are in [`settings_pages`](super::settings_pages) and the work behind the buttons is done by
//! the [`Requester`]. This file draws the frame: a flat sidebar with an icon per page, the open
//! page as titled cards of rows in a column that does not stretch, and a Save bar.
//!
//! The window exists only while it is open: closing it drops the view and everything it holds.
//! Only the open page is built, so a closed page costs nothing.

use std::rc::Rc;

use anyhow::Result;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, Theme, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, Context, Entity, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, Render,
    StatefulInteractiveElement as _, Styled as _, TitlebarOptions, Window, WindowBounds,
    WindowOptions, div, px, rgb, size,
};

use super::Requester;
use super::events::GuiEvent;
use super::protocol::{GuiKind, Request};
use super::settings_model::{SettingsModel, Tone};
use super::settings_pages::{PAGES, Section};

/// The open Settings window, as the owner of the windows sees it.
pub struct SettingsWindow {
    handle: gpui_kit::AnyWindowHandle,
    view: Entity<SettingsView>,
}

impl SettingsWindow {
    /// Open the window. `backend` does the work behind it.
    pub fn open(cx: &mut App, backend: Rc<dyn Requester>) -> Result<Self> {
        let options = WindowOptions {
            titlebar: Some(TitlebarOptions {
                title: Some("Emily Settings".into()),
                ..TitlebarOptions::default()
            }),
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(900.), px(660.)),
                cx,
            ))),
            window_min_size: Some(size(px(720.), px(480.))),
            ..WindowOptions::default()
        };
        let (handle, view) = gpui_kit::open_window(options, cx, |window, cx| {
            cx.new(|cx| SettingsView::new(backend, 0, window, cx))
        })?;
        Ok(Self { handle, view })
    }

    /// The window is still there (the person has not closed it).
    pub fn is_open(&self, cx: &mut App) -> bool {
        self.handle.update(cx, |_, _, _| ()).is_ok()
    }

    /// Bring the window to the front.
    pub fn activate(&self, cx: &mut App) {
        let _ = self
            .handle
            .update(cx, |_, window, _| window.activate_window());
    }

    /// Hand an event from the background work to the window.
    pub fn deliver(&self, event: GuiEvent, cx: &mut App) {
        self.view.update(cx, |view, cx| view.on_event(event, cx));
    }
}

// ----- the look -----

/// Emily's accent: the violet of the orb.
fn accent(dark: bool) -> Hsla {
    rgb(if dark { 0x8478ff } else { 0x6a5cff }).into()
}

/// The colours of the frame, for the light or the dark look.
struct Look {
    /// Behind everything.
    window: Hsla,
    /// The sidebar.
    sidebar: Hsla,
    /// A card of rows.
    card: Hsla,
    /// The hairlines between rows and around cards.
    hairline: Hsla,
    /// Section headings and notes.
    secondary: Hsla,
}

fn look(dark: bool) -> Look {
    let color = |hex: u32| -> Hsla { rgb(hex).into() };
    if dark {
        Look {
            window: color(0x1c1c1e),
            sidebar: color(0x252527),
            card: color(0x2c2c2e),
            hairline: gpui_kit::hsla(0.0, 0.0, 1.0, 0.1),
            secondary: color(0x9a9aa2),
        }
    } else {
        Look {
            window: color(0xf2f2f7),
            sidebar: color(0xe8e8ee),
            card: color(0xffffff),
            hairline: gpui_kit::hsla(0.0, 0.0, 0.0, 0.09),
            secondary: color(0x6c6c72),
        }
    }
}

/// Follow the system's light or dark look and put Emily's accent on the controls.
fn apply_look(window: &mut Window, cx: &mut App) {
    Theme::sync_system_appearance(Some(window), cx);
    apply_accent(cx);
}

/// Put Emily's accent and text size on the theme in force (after any change of its mode).
pub(super) fn apply_accent(cx: &mut App) {
    let theme = Theme::global_mut(cx);
    let accent = accent(theme.is_dark());
    let white: Hsla = rgb(0xffffff).into();
    theme.font_size = px(14.);
    // Each colour lives twice in the theme: as a field and as a token the buttons read.
    macro_rules! paint {
        ($($field:ident = $color:expr),+ $(,)?) => {$(
            let color: Hsla = $color;
            theme.$field = color;
            theme.tokens.$field = color.into();
        )+};
    }
    paint!(
        primary = accent,
        primary_hover = accent.opacity(0.9),
        primary_active = accent.opacity(0.8),
        primary_foreground = white,
        button_primary = accent,
        button_primary_hover = accent.opacity(0.9),
        button_primary_active = accent.opacity(0.8),
        button_primary_foreground = white,
        ring = accent,
        switch = accent,
        slider_bar = accent,
    );
}

// ----- the view -----

/// The view inside the window.
pub(super) struct SettingsView {
    model: Entity<SettingsModel>,
    backend: Rc<dyn Requester>,
    /// The page on show (an index into [`PAGES`]).
    page: usize,
}

impl SettingsView {
    pub(super) fn new(
        backend: Rc<dyn Requester>,
        page: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        apply_look(window, cx);
        window.observe_window_appearance(apply_look).detach();
        let model = cx.new(|_| SettingsModel::new());
        cx.observe(&model, |_, _, cx| cx.notify()).detach();
        // Closing the window ends whatever it started (a microphone check, for one).
        let owner = Rc::clone(&backend);
        cx.on_release(move |_, _| owner.window_closed()).detach();
        backend.request(GuiKind::Settings, Request::Ready);
        backend.request(GuiKind::Settings, Request::ListMics);
        Self {
            model,
            backend,
            page: page.min(PAGES.len() - 1),
        }
    }

    pub(super) fn on_event(&mut self, event: GuiEvent, cx: &mut Context<Self>) {
        self.model.update(cx, |model, cx| {
            model.apply(event);
            cx.notify();
        });
    }

    /// The sidebar: one flat list, the open page filled with the accent.
    fn sidebar(&self, look: &Look, cx: &mut Context<Self>) -> impl IntoElement {
        let (dark, hairline) = (cx.theme().is_dark(), look.hairline);
        v_flex()
            .w(px(200.))
            .flex_none()
            .h_full()
            .gap_1()
            .px_3()
            .py_4()
            .bg(look.sidebar)
            .border_r_1()
            .border_color(look.hairline)
            .children(PAGES.iter().enumerate().map(|(ix, page)| {
                let selected = ix == self.page;
                div()
                    .id(("page", ix))
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded(px(8.))
                    .cursor_pointer()
                    .text_size(px(14.))
                    .when(selected, |item| {
                        item.bg(accent(dark)).text_color(rgb(0xffffff))
                    })
                    .when(!selected, |item| item.hover(|hover| hover.bg(hairline)))
                    .child(Icon::new(page.icon).size_4())
                    .child(page.title)
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.page = ix;
                        cx.notify();
                    }))
            }))
    }

    /// The open page: its title and its sections as cards.
    fn content(
        &self,
        look: &Look,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let page = &PAGES[self.page];
        let sections: Vec<Section> = (page.build)(&self.model, &self.backend, cx);
        let mut cards = Vec::new();
        for (group_ix, section) in sections.into_iter().enumerate() {
            cards.push(section_view(section, self.page, group_ix, look, window, cx));
        }
        div()
            .id("page")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(640.))
                    .mx_auto()
                    .px_6()
                    .py_5()
                    .gap_5()
                    .child(
                        div()
                            .text_xl()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(page.title),
                    )
                    .children(cards),
            )
    }

    /// The bar at the bottom: what is going on, Close and Save.
    fn footer(&self, look: &Look, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.model.read(cx);
        let line = state.footer();
        let color = match line.tone {
            Tone::Muted => look.secondary,
            Tone::Good => cx.theme().success,
            Tone::Warn => cx.theme().warning,
            Tone::Bad => cx.theme().danger,
        };
        let save_enabled = state.can_save();
        let (model, backend) = (self.model.clone(), Rc::clone(&self.backend));
        h_flex()
            .w_full()
            .gap_3()
            .px_5()
            .py_3()
            .items_center()
            .border_t_1()
            .border_color(look.hairline)
            .child(div().flex_1().text_sm().text_color(color).child(line.text))
            .child(
                Button::new("close")
                    .label("Close")
                    .on_click(|_, window, _| window.remove_window()),
            )
            .child(
                Button::new("save")
                    .primary()
                    .label("Save")
                    .disabled(!save_enabled)
                    .on_click(move |_, _, cx| {
                        let request = model.update(cx, |m, cx| {
                            let request = m.begin_save();
                            cx.notify();
                            request
                        });
                        if let Some(save) = request {
                            if let Some(on) = save.login {
                                backend.request(GuiKind::Settings, Request::SetLogin { on });
                            }
                            backend.request(
                                GuiKind::Settings,
                                Request::SaveSettings {
                                    settings: Box::new(save.form),
                                },
                            );
                        }
                    }),
            )
    }
}

/// A section: its small heading, an optional note, and the card of rows.
fn section_view(
    section: Section,
    page_ix: usize,
    group_ix: usize,
    look: &Look,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let mut rows = Vec::new();
    for (item_ix, item) in section.items.into_iter().enumerate() {
        let key = format!("p{page_ix}g{group_ix}i{item_ix}");
        rows.push(
            div()
                .px_4()
                .py_3()
                .when(item_ix > 0, |row| {
                    row.border_t_1().border_color(look.hairline)
                })
                .child(item.render(key, window, cx)),
        );
    }
    let has_rows = !rows.is_empty();
    v_flex()
        .gap_1p5()
        .when_some(section.title, |this, title| {
            this.child(
                div()
                    .px_1()
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(look.secondary)
                    .child(title),
            )
        })
        .when_some(section.note, |this, note| {
            this.child(
                div()
                    .px_1()
                    .text_size(px(12.))
                    .text_color(look.secondary)
                    .child(note),
            )
        })
        .when(has_rows, |this| {
            this.child(
                v_flex()
                    .rounded(px(10.))
                    .bg(look.card)
                    .border_1()
                    .border_color(look.hairline)
                    .overflow_hidden()
                    .children(rows),
            )
        })
        .into_any_element()
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let look = look(cx.theme().is_dark());
        let (fatal, ready) = {
            let model = self.model.read(cx);
            (model.fatal.clone(), model.init().is_some())
        };
        let main = if let Some(why) = fatal {
            centered(why, &look).into_any_element()
        } else if !ready {
            centered("Loading\u{2026}".to_owned(), &look).into_any_element()
        } else {
            self.content(&look, window, cx).into_any_element()
        };
        h_flex()
            .size_full()
            .bg(look.window)
            .text_color(cx.theme().foreground)
            .child(self.sidebar(&look, cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(main)
                    .child(self.footer(&look, cx)),
            )
    }
}

fn centered(text: String, look: &Look) -> impl IntoElement {
    div()
        .flex_1()
        .flex()
        .items_center()
        .justify_center()
        .text_color(look.secondary)
        .child(text)
}
