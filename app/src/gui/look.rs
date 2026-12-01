//! Emily's look for the windows: the system's light or dark appearance with the violet of the
//! orb as the accent colour on buttons, switches and sliders.

use gpui_kit::component::Theme;
use gpui_kit::{App, Hsla, Window, px, rgb};

/// Emily's accent: the violet of the orb.
pub(super) fn accent(dark: bool) -> Hsla {
    rgb(if dark { 0x8478ff } else { 0x6a5cff }).into()
}

/// Follow the system's light or dark look and put Emily's accent on the controls.
pub(super) fn apply_look(window: &mut Window, cx: &mut App) {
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
        progress_bar = accent,
    );
}
