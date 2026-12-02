//! A developer tool: draw the Settings and Setup windows into PNG files, without opening a
//! window.
//!
//! gpui can render a window into an image off screen (Metal on macOS), so the look of the
//! windows can be checked, light and dark, on every page and step, without a screen, a microphone, the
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
    AnyWindowHandle, App, AppContext as _, Bounds, Context, Entity, HeadlessAppContext, Window,
    WindowBounds, WindowOptions, px, size,
};

use super::Requester;
use super::events::{
    DeviceCode, EnrollEnd, GuiEvent, ModelState, Outcome, PluginInfo, ProviderInfo, SearchKey,
    SettingsInit, SetupInit, VoiceInfo, VoicevoxInfo, WakeResult,
};
use super::look::apply_accent;
use super::protocol::{GuiKind, Request};
use super::settings::read;
use super::settings_view::SettingsView;
use super::setup_view::SetupView;
use super::status::{ModelRow, Status, StepId, StepInfo};

/// The window size and the number of pages in the sidebar.
const WINDOW: (f32, f32) = (900.0, 660.0);
const PAGES: usize = 8;
/// The Setup window's size.
const SETUP_WINDOW: (f32, f32) = super::setup_view::WINDOW;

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
        plugins: crate::plugins::compiled(&emily_core::Config::default())
            .into_iter()
            .map(|(manifest, _)| PluginInfo {
                manifest,
                status: crate::plugins::statuses(std::path::Path::new("/nonexistent"))
                    .into_iter()
                    .find(|(id, _)| *id == manifest.id)
                    .map(|(_, lines)| lines)
                    .unwrap_or_default(),
            })
            .collect(),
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

/// A window of `size` showing the view `build` makes, with `feed` run on it afterwards, drawn in
/// `mode` into `dir/name.png`.
fn shoot<V: 'static + gpui_kit::Render>(
    dir: &std::path::Path,
    name: &str,
    mode: ThemeMode,
    window_size: (f32, f32),
    build: impl FnOnce(&mut Window, &mut Context<V>) -> V,
    feed: impl FnOnce(&Entity<V>, &mut Window, &mut App),
) -> Result<()> {
    let mut cx = HeadlessAppContext::with_platform(
        current_platform(true).text_system(),
        Arc::new(crate::assets::Assets),
        current_headless_renderer,
    );
    cx.update(gpui_kit::init);
    let (handle, view): (AnyWindowHandle, Entity<V>) = cx
        .update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Default::default(),
                        size: size(px(window_size.0), px(window_size.1)),
                    })),
                    focus: false,
                    show: false,
                    ..WindowOptions::default()
                },
                cx,
                |window, cx| cx.new(|cx| build(window, cx)),
            )
        })
        .context("could not open the window")?;
    cx.update(|cx| {
        Theme::change(mode, None, cx);
        apply_accent(cx);
    });
    cx.update_window(handle, |_, window, cx| feed(&view, window, cx))
        .context("could not feed the window")?;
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

/// Draw settings page `page` in `mode`.
fn shoot_settings(dir: &std::path::Path, page: usize, mode: ThemeMode, name: &str) -> Result<()> {
    shoot(
        dir,
        name,
        mode,
        WINDOW,
        |window, cx| SettingsView::new(Rc::new(Silent), page, window, cx),
        |view, _, cx| {
            view.update(cx, |view, cx| {
                view.on_event(GuiEvent::SettingsInit(Box::new(made_up_facts())), cx);
            });
        },
    )
}

// ----- Setup -----

fn step(id: StepId, title: &'static str, done: bool) -> StepInfo {
    StepInfo {
        id,
        title,
        skippable: !matches!(
            id,
            StepId::Welcome | StepId::Key | StepId::Models | StepId::Done
        ),
        done,
        skipped: false,
    }
}

fn model_row(id: &str, label: &str, mb: u64, installed: bool) -> ModelRow {
    ModelRow {
        id: id.into(),
        label: label.into(),
        size_bytes: mb * 1_000_000,
        size: format!("{mb} MB"),
        installed,
    }
}

/// Made-up facts for the Setup window, starting at `start`. `fresh` is a computer with no key
/// and no models; otherwise the key and models are there.
fn setup_facts(start: StepId, fresh: bool, windows: bool) -> SetupInit {
    let mut ids = vec![
        (StepId::Welcome, "Welcome"),
        (StepId::Key, "Your key"),
        (StepId::Models, "Downloads"),
        (StepId::Microphone, "Microphone"),
        (StepId::Wake, "Hey Emily"),
        (StepId::Voice, "Your voice"),
    ];
    if windows {
        ids.push((StepId::Microsoft, "Microsoft"));
    }
    ids.extend([(StepId::Login, "Start at login"), (StepId::Done, "Done")]);
    let steps: Vec<StepInfo> = ids
        .into_iter()
        .map(|(id, title)| {
            step(
                id,
                title,
                !fresh && matches!(id, StepId::Key | StepId::Models),
            )
        })
        .collect();
    let start = steps.iter().position(|s| s.id == start).unwrap_or(0);
    SetupInit {
        name: "Emily".into(),
        wake_phrase: "Hey Emily".into(),
        windows,
        status: Status {
            provider: "deepseek".into(),
            needs_key: fresh,
            models: vec![
                model_row("stt", "Understands your speech", 574, !fresh),
                model_row("tts", "Emily\u{2019}s voice", 330, !fresh),
                model_row("kws", "Hears \u{201C}Hey Emily\u{201D}", 22, !fresh),
            ],
        },
        provider_name: "DeepSeek".into(),
        has_key_page: true,
        missing_size: "926 MB".into(),
        steps,
        start,
        has_voice: false,
        login_on: false,
        signed_in: false,
        client_id: String::new(),
        input_device: String::new(),
        sentences: 6,
        keystore: "the macOS Keychain".into(),
        hotkey: "Option+Space".into(),
    }
}

/// One Setup picture: a name, the facts and what then happens to the window.
struct Scene {
    name: &'static str,
    facts: SetupInit,
    /// Presses and answers, applied in order.
    script: fn(&mut SetupView, &mut Window, &mut Context<SetupView>),
}

fn event(view: &mut SetupView, e: GuiEvent, window: &mut Window, cx: &mut Context<SetupView>) {
    view.on_event(e, window, cx);
}

fn scenes() -> Vec<Scene> {
    let fresh = |at| setup_facts(at, true, false);
    let ready = |at| setup_facts(at, false, false);
    vec![
        Scene {
            name: "01-welcome",
            facts: fresh(StepId::Welcome),
            script: |_, _, _| {},
        },
        Scene {
            name: "02-key",
            facts: fresh(StepId::Key),
            script: |_, _, _| {},
        },
        Scene {
            name: "02-key-error",
            facts: fresh(StepId::Key),
            script: |v, w, cx| {
                v.model_mut().submit_key("sk-not-a-real-key");
                event(
                    v,
                    GuiEvent::KeyResult {
                        provider: "deepseek".into(),
                        outcome: Outcome::failure(
                            "DeepSeek did not accept this key. Check that you copied all of it.",
                        ),
                    },
                    w,
                    cx,
                );
            },
        },
        Scene {
            name: "02-key-saved",
            facts: ready(StepId::Key),
            script: |v, w, cx| {
                event(
                    v,
                    GuiEvent::KeyResult {
                        provider: "deepseek".into(),
                        outcome: Outcome::success("Your key works and is saved."),
                    },
                    w,
                    cx,
                );
            },
        },
        Scene {
            name: "03-models",
            facts: fresh(StepId::Models),
            script: |_, _, _| {},
        },
        Scene {
            name: "03-models-downloading",
            facts: fresh(StepId::Models),
            script: |v, w, cx| {
                v.model_mut().download();
                event(
                    v,
                    GuiEvent::Model {
                        id: "stt".into(),
                        state: ModelState::Done,
                    },
                    w,
                    cx,
                );
                event(
                    v,
                    GuiEvent::Model {
                        id: "tts".into(),
                        state: ModelState::Downloading(42),
                    },
                    w,
                    cx,
                );
            },
        },
        Scene {
            name: "03-models-failed",
            facts: fresh(StepId::Models),
            script: |v, w, cx| {
                v.model_mut().download();
                event(
                    v,
                    GuiEvent::Model {
                        id: "stt".into(),
                        state: ModelState::Done,
                    },
                    w,
                    cx,
                );
                event(
                    v,
                    GuiEvent::Model {
                        id: "tts".into(),
                        state: ModelState::Failed("offline".into()),
                    },
                    w,
                    cx,
                );
                event(v, GuiEvent::ModelsDone(Outcome::failure("")), w, cx);
            },
        },
        Scene {
            name: "03-models-done",
            facts: ready(StepId::Models),
            script: |_, _, _| {},
        },
        Scene {
            name: "04-microphone",
            facts: ready(StepId::Microphone),
            script: |v, w, cx| {
                event(
                    v,
                    GuiEvent::Mics(vec!["MacBook Pro Microphone".into(), "USB Audio".into()]),
                    w,
                    cx,
                );
            },
        },
        Scene {
            name: "04-microphone-testing",
            facts: ready(StepId::Microphone),
            script: |v, w, cx| {
                event(
                    v,
                    GuiEvent::Mics(vec!["MacBook Pro Microphone".into()]),
                    w,
                    cx,
                );
                v.model_mut().test_mic();
                event(v, GuiEvent::Level(0.55), w, cx);
            },
        },
        Scene {
            name: "04-microphone-silent",
            facts: ready(StepId::Microphone),
            script: |v, w, cx| {
                v.model_mut().test_mic();
                event(
                    v,
                    GuiEvent::MicResult {
                        outcome: Outcome::failure(
                            "Emily hears nothing from the microphone. Allow it in System Settings, \
                             Privacy & Security, Microphone, or choose another microphone.",
                        ),
                        peak: 0.0,
                    },
                    w,
                    cx,
                );
            },
        },
        Scene {
            name: "05-wake",
            facts: ready(StepId::Wake),
            script: |_, _, _| {},
        },
        Scene {
            name: "05-wake-heard",
            facts: ready(StepId::Wake),
            script: |v, w, cx| {
                v.model_mut().wake_test();
                event(v, GuiEvent::WakeResult(WakeResult::Heard), w, cx);
            },
        },
        Scene {
            name: "05-wake-training",
            facts: ready(StepId::Wake),
            script: |v, w, cx| {
                v.model_mut().wake_train();
                event(v, GuiEvent::TrainSay("Hey Emily".into()), w, cx);
                event(v, GuiEvent::TrainRecording, w, cx);
                event(v, GuiEvent::Level(0.4), w, cx);
            },
        },
        Scene {
            name: "06-voice",
            facts: ready(StepId::Voice),
            script: |_, _, _| {},
        },
        Scene {
            name: "06-voice-recording",
            facts: ready(StepId::Voice),
            script: |v, w, cx| {
                v.model_mut().enroll_start();
                event(
                    v,
                    GuiEvent::EnrollSay(
                        "[2/6]  Read this aloud:\n    \u{201C}The quick brown fox jumps over the lazy dog.\u{201D}"
                            .into(),
                    ),
                    w,
                    cx,
                );
                event(v, GuiEvent::EnrollReady, w, cx);
                v.model_mut().enroll_go();
                event(v, GuiEvent::EnrollRecording, w, cx);
                event(v, GuiEvent::Level(0.7), w, cx);
            },
        },
        Scene {
            name: "06-voice-saved",
            facts: SetupInit {
                has_voice: true,
                ..ready(StepId::Voice)
            },
            script: |v, w, cx| {
                event(v, GuiEvent::EnrollDone(EnrollEnd::Cancelled), w, cx);
            },
        },
        Scene {
            name: "07-microsoft",
            facts: setup_facts(StepId::Microsoft, false, true),
            script: |_, _, _| {},
        },
        Scene {
            name: "07-microsoft-code",
            facts: setup_facts(StepId::Microsoft, false, true),
            script: |v, w, cx| {
                v.model_mut()
                    .sign_in("11111111-2222-3333-4444-555555555555");
                event(
                    v,
                    GuiEvent::MicrosoftCode(DeviceCode {
                        url: "https://microsoft.com/devicelogin".into(),
                        code: "ABCD-1234".into(),
                        minutes: 15,
                    }),
                    w,
                    cx,
                );
            },
        },
        Scene {
            name: "08-login",
            facts: ready(StepId::Login),
            script: |_, _, _| {},
        },
        Scene {
            name: "09-done",
            facts: ready(StepId::Done),
            script: |_, _, _| {},
        },
    ]
}

/// Draw one Setup scene in `mode`.
fn shoot_setup(dir: &std::path::Path, scene: &Scene, mode: ThemeMode, name: &str) -> Result<()> {
    shoot(
        dir,
        name,
        mode,
        SETUP_WINDOW,
        |window, cx| SetupView::new(Rc::new(Silent), window, cx),
        |view, window, cx| {
            view.update(cx, |view, cx| {
                view.on_event(
                    GuiEvent::SetupInit(Box::new(scene.facts.clone())),
                    window,
                    cx,
                );
                (scene.script)(view, window, cx);
                cx.notify();
            });
        },
    )
}

/// Draw every Settings page and every Setup step, light and dark, into `dir`.
pub fn run(dir: &std::path::Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
    for page in 0..PAGES {
        for (mode, tag) in [(ThemeMode::Light, "light"), (ThemeMode::Dark, "dark")] {
            shoot_settings(dir, page, mode, &format!("settings-{page}-{tag}"))?;
        }
    }
    for scene in scenes() {
        for (mode, tag) in [(ThemeMode::Light, "light"), (ThemeMode::Dark, "dark")] {
            shoot_setup(dir, &scene, mode, &format!("setup-{}-{tag}", scene.name))?;
        }
    }
    Ok(())
}
