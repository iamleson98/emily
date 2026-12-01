//! A developer tool: draw the Settings window into PNG files, without opening a window.
//!
//! gpui can render a window into an image off screen (Metal on macOS), so the look of the
//! window can be checked, light and dark, on every page, without a screen, a microphone, the
//! key store or a running Emily. The view is given a [`Silent`] backend and made-up facts.
//!
//! ```text
//! cargo run -p emily --features preview -- preview-settings /some/folder
//! ```
//!
//! It is a command of its own (not a test) because gpui must be started on the main thread.

use anyhow::{Context as _, Result};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::platform::{current_headless_renderer, current_platform};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, HeadlessAppContext, WindowBounds, WindowOptions, px,
    size,
};

use super::Requester;
use super::events::{
    GuiEvent, PluginInfo, ProviderInfo, SearchKey, SettingsInit, VoiceInfo, VoicevoxInfo,
};
use super::protocol::{GuiKind, Request};
use super::settings::read;
use super::settings_view::{SettingsView, apply_accent};

/// The window size and the number of pages in the sidebar.
const WINDOW: (f32, f32) = (900.0, 660.0);
const PAGES: usize = 7;

/// A backend that does nothing: no key store, no microphone, no files.
struct Silent;

impl Requester for Silent {
    fn request(&self, _kind: GuiKind, _request: Request) {}
    fn window_closed(&self) {}
}

fn provider(id: &str, label: &str, key_ready: bool) -> ProviderInfo {
    ProviderInfo {
        id: id.into(),
        label: label.into(),
        needs_key: true,
        key_ready,
        fast: Some(format!("{id}-fast")),
        smart: Some(format!("{id}-smart")),
        has_page: true,
    }
}

fn made_up_facts() -> SettingsInit {
    let mut settings = read(&emily_core::Config::default());
    settings.home_location = "London".into();
    settings.workspace = "/Users/ada/Emily".into();
    settings.plugins.enabled.insert("japanese".into(), true);
    SettingsInit {
        settings,
        voices: vec![
            VoiceInfo {
                id: "af_heart".into(),
                label: "Heart (US, woman)".into(),
            },
            VoiceInfo {
                id: "bm_george".into(),
                label: "George (UK, man)".into(),
            },
        ],
        voicevox: Some(VoicevoxInfo {
            installed: false,
            size: "1.2 GB".into(),
        }),
        plugins: vec![PluginInfo {
            id: "japanese".into(),
            title: "Japanese tutor".into(),
            blurb: "Practise Japanese words with their reading and pitch accent.".into(),
        }],
        providers: vec![
            provider("deepseek", "DeepSeek", true),
            provider("anthropic", "Anthropic", false),
        ],
        search_keys: vec![
            SearchKey {
                id: "tavily".into(),
                ready: false,
            },
            SearchKey {
                id: "brave".into(),
                ready: true,
            },
        ],
        wake_phrase: "Hey Emily".into(),
        login_on: true,
        has_voice: true,
        config_path: "/Users/ada/Library/Application Support/Emily/config.toml".into(),
        windows: false,
        keystore: "the macOS Keychain".into(),
    }
}

/// Draw page `page` in `mode` and write it to `dir`.
fn shoot(dir: &std::path::Path, page: usize, mode: ThemeMode, name: &str) -> Result<()> {
    let mut cx = HeadlessAppContext::with_platform(
        current_platform(true).text_system(),
        Arc::new(crate::assets::Assets),
        current_headless_renderer,
    );
    cx.update(gpui_kit::init);
    let (handle, view): (AnyWindowHandle, _) = cx
        .update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Default::default(),
                        size: size(px(WINDOW.0), px(WINDOW.1)),
                    })),
                    focus: false,
                    show: false,
                    ..WindowOptions::default()
                },
                cx,
                |window, cx| cx.new(|cx| SettingsView::new(Rc::new(Silent), page, window, cx)),
            )
        })
        .context("could not open the window")?;
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            view.on_event(GuiEvent::SettingsInit(Box::new(made_up_facts())), cx);
        });
        Theme::change(mode, None, cx);
        apply_accent(cx);
    });
    cx.run_until_parked();
    // Two frames: the first lays the page out, the second draws what the layout settled on.
    for _ in 0..2 {
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .context("could not draw a frame")?;
        cx.run_until_parked();
    }
    let image = cx
        .capture_screenshot(handle)
        .context("offscreen rendering is not available")?;
    let path = dir.join(format!("{name}.png"));
    image
        .save(&path)
        .with_context(|| format!("could not write {}", path.display()))
}

/// Draw every page, light and dark, into `dir`.
pub fn run(dir: &std::path::Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
    for page in 0..PAGES {
        shoot(
            dir,
            page,
            ThemeMode::Light,
            &format!("settings-{page}-light"),
        )?;
        shoot(dir, page, ThemeMode::Dark, &format!("settings-{page}-dark"))?;
    }
    Ok(())
}
