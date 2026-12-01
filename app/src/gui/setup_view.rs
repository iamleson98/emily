//! The Setup window, drawn with gpui.
//!
//! [`SetupView`] is a thin layer: the state and every decision live in
//! [`SetupModel`](super::setup_model::SetupModel) (tested without a screen), and the work behind
//! the buttons is [`Backend`](super::tasks::Backend). This file lays the model out: a row of
//! steps at the top, one step in a scrolling area in the middle and the Back / Next bar at the
//! bottom, and turns clicks into [`Request`]s.
//!
//! The window exists only while it is open: closing it drops the view and everything it holds,
//! and tells the backend, which ends any microphone work.

use std::rc::Rc;

use anyhow::Result;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, IndexPath, Theme, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, Context, Div, Entity, Focusable as _,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, TitlebarOptions, Window,
    WindowBounds, WindowOptions, div, px, size,
};

use super::Requester;
use super::events::GuiEvent;
use super::protocol::{GuiKind, Link, Request};
use super::settings_model::{StatusLine, Tone};
use super::setup_model::{Action, DEFAULT_MIC, PillState, SetupModel, VoicePhase};
use super::status::StepId;

/// The window's size. The content area inside it keeps one size for every step.
pub(super) const WINDOW: (f32, f32) = (740.0, 620.0);

/// The open Setup window, as the owner of the windows sees it.
pub struct SetupWindow {
    handle: gpui_kit::AnyWindowHandle,
    view: Entity<SetupView>,
}

impl SetupWindow {
    /// Open the window. `backend` does the work behind it.
    pub fn open(cx: &mut App, backend: Rc<dyn Requester>) -> Result<Self> {
        let options = WindowOptions {
            titlebar: Some(TitlebarOptions {
                title: Some("Emily Setup".into()),
                ..TitlebarOptions::default()
            }),
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(WINDOW.0), px(WINDOW.1)),
                cx,
            ))),
            window_min_size: Some(size(px(680.), px(520.))),
            ..WindowOptions::default()
        };
        let (handle, view) = gpui_kit::open_window(options, cx, |window, cx| {
            cx.new(|cx| SetupView::new(backend, window, cx))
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

    /// Close the window (it may already be closed).
    pub fn close(&self, cx: &mut App) {
        let _ = self
            .handle
            .update(cx, |_, window, _| window.remove_window());
    }

    /// Hand an event from the background work to the window.
    pub fn deliver(&self, event: GuiEvent, cx: &mut App) {
        let _ = self.handle.update(cx, |_, window, cx| {
            self.view
                .update(cx, |view, cx| view.on_event(event, window, cx));
        });
    }
}

/// The view inside the window.
pub(super) struct SetupView {
    model: SetupModel,
    backend: Rc<dyn Requester>,
    /// The masked box for the API key.
    key_input: Entity<InputState>,
    /// The box for the Microsoft application id.
    client_input: Entity<InputState>,
    /// The list of microphones.
    mic_select: Entity<SelectState<Vec<SharedString>>>,
    /// The step the last change left on screen (to start it right: focus, ...).
    shown: Option<StepId>,
    _subscriptions: Vec<Subscription>,
}

impl SetupView {
    pub(super) fn new(
        backend: Rc<dyn Requester>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Theme::sync_system_appearance(Some(window), cx);
        window
            .observe_window_appearance(|window, cx| {
                Theme::sync_system_appearance(Some(window), cx);
            })
            .detach();
        let key_input = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("Paste your key here")
        });
        let client_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Application (client) ID"));
        let mic_select = cx.new(|cx| {
            SelectState::new(
                vec![SharedString::from(DEFAULT_MIC)],
                Some(IndexPath::default()),
                window,
                cx,
            )
        });
        let subscriptions = vec![
            cx.subscribe_in(
                &key_input,
                window,
                |this, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.save_key(window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &client_input,
                window,
                |this, _, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.sign_in(cx);
                    }
                },
            ),
            cx.subscribe(
                &mic_select,
                |this, _, event: &SelectEvent<Vec<SharedString>>, cx| {
                    let SelectEvent::Confirm(choice) = event;
                    if let Some(name) = choice {
                        this.model.choose_mic(name);
                        cx.notify();
                    }
                },
            ),
        ];
        // Closing the window ends whatever it started (a microphone check, for one).
        let owner = Rc::clone(&backend);
        cx.on_release(move |_, _| owner.window_closed()).detach();
        backend.request(GuiKind::Setup, Request::Ready);
        Self {
            model: SetupModel::new(),
            backend,
            key_input,
            client_input,
            mic_select,
            shown: None,
            _subscriptions: subscriptions,
        }
    }

    /// The model, for the offscreen preview to press buttons that need no window.
    #[cfg(feature = "preview")]
    pub(super) fn model_mut(&mut self) -> &mut SetupModel {
        &mut self.model
    }

    /// Follow one event from the background work.
    pub(super) fn on_event(
        &mut self,
        event: GuiEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let first = matches!(event, GuiEvent::SetupInit(_));
        let mics = first || matches!(event, GuiEvent::Mics(_));
        let requests = self.model.apply(event);
        self.send_all(requests);
        if first {
            let id = self
                .model
                .init()
                .map(|i| i.client_id.clone())
                .unwrap_or_default();
            self.client_input
                .update(cx, |input, cx| input.set_value(id, window, cx));
        }
        if mics {
            self.sync_mics(window, cx);
        }
        self.settle(window, cx);
    }

    /// Show the model's microphones in the list.
    fn sync_mics(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let names: Vec<SharedString> = self
            .model
            .mic
            .choices()
            .into_iter()
            .map(SharedString::from)
            .collect();
        let chosen = SharedString::from(self.model.mic.selected_name());
        self.mic_select.update(cx, |select, cx| {
            select.set_items(names, window, cx);
            select.set_selected_value(&chosen, window, cx);
        });
    }

    /// After a change: start a new step right, then draw.
    fn settle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let step = self.model.step();
        if step != self.shown {
            self.shown = step;
            if step == Some(StepId::Key) {
                let focus = self.key_input.read(cx).focus_handle(cx);
                focus.focus(window, cx);
            }
        }
        cx.notify();
    }

    fn send_all(&self, requests: Vec<Request>) {
        for request in requests {
            self.backend.request(GuiKind::Setup, request);
        }
    }

    fn send(&self, request: Option<Request>) {
        if let Some(request) = request {
            self.backend.request(GuiKind::Setup, request);
        }
    }

    /// Send what an action asks, close the window if it says so, and draw.
    fn run(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        self.send_all(action.requests);
        if action.close {
            window.remove_window();
        } else {
            self.settle(window, cx);
        }
    }

    fn save_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.key_input.read(cx).value().to_string();
        let request = self.model.submit_key(&typed);
        if request.is_some() {
            // The key goes to the key store; it must not stay on the screen.
            self.key_input
                .update(cx, |input, cx| input.set_value("", window, cx));
        }
        self.send(request);
        cx.notify();
    }

    fn sign_in(&mut self, cx: &mut Context<Self>) {
        let id = self.client_input.read(cx).value().to_string();
        let request = self.model.sign_in(&id);
        self.send(request);
        cx.notify();
    }
}

impl Render for SetupView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = if let Some(why) = self.model.fatal.clone() {
            centered(why, cx).into_any_element()
        } else if self.model.init().is_none() {
            centered("Loading\u{2026}".to_owned(), cx).into_any_element()
        } else {
            v_flex()
                .flex_1()
                .min_h_0()
                .child(self.pills(cx))
                .child(
                    div()
                        .id("step")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .px_8()
                        .py_5()
                        .child(self.step_view(cx)),
                )
                .into_any_element()
        };
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(body)
            .child(self.footer(cx))
    }
}

// ----- small pieces -----

fn centered(text: String, cx: &App) -> impl IntoElement {
    div()
        .flex_1()
        .flex()
        .items_center()
        .justify_center()
        .px_8()
        .text_color(cx.theme().muted_foreground)
        .child(text)
}

fn tone_color(tone: Tone, cx: &App) -> gpui_kit::Hsla {
    match tone {
        Tone::Muted => cx.theme().muted_foreground,
        Tone::Good => cx.theme().success,
        Tone::Warn => cx.theme().warning,
        Tone::Bad => cx.theme().danger,
    }
}

fn heading(text: impl Into<SharedString>) -> Div {
    div()
        .text_2xl()
        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
        .pb_2()
        .child(text.into())
}

fn paragraph(text: impl Into<SharedString>) -> Div {
    div()
        .pb_3()
        .line_height(gpui_kit::relative(1.5))
        .child(text.into())
}

fn muted(text: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .pb_3()
        .text_sm()
        .line_height(gpui_kit::relative(1.5))
        .text_color(cx.theme().muted_foreground)
        .child(text.into())
}

/// A box that groups what belongs together.
fn card(cx: &App) -> Div {
    v_flex()
        .w_full()
        .gap_3()
        .p_4()
        .rounded_lg()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().secondary)
}

/// A line of answer text (always as tall as two lines, so a long answer does not move the
/// controls below it).
fn status(line: Option<&StatusLine>, tall: bool, cx: &App) -> Div {
    let (text, tone) = line.map_or((String::new(), Tone::Muted), |l| (l.text.clone(), l.tone));
    let mut line = div()
        .w_full()
        .text_sm()
        .line_height(gpui_kit::relative(1.4))
        .text_color(tone_color(tone, cx))
        .child(text);
    if tall {
        line = line.min_h(px(40.0));
    } else {
        line = line.min_h(px(20.0));
    }
    line
}

/// The level of the microphone, or the progress of something, as a thin bar.
fn bar(id: impl Into<gpui_kit::ElementId>, value: f32) -> Progress {
    Progress::new(id).value(value).h(px(8.0))
}

/// The big words to read or say.
fn quote(text: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .w_full()
        .py_2()
        .text_xl()
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .line_height(gpui_kit::relative(1.4))
        .text_color(cx.theme().foreground)
        .child(text.into())
}

impl SetupView {
    /// The row of steps.
    fn pills(&self, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        h_flex()
            .w_full()
            .flex_none()
            .flex_wrap()
            .gap_1p5()
            .px_8()
            .pt_4()
            .pb_1()
            .children(self.model.pills().into_iter().map(|pill| {
                let (background, color, label) = match pill.state {
                    PillState::Now => (
                        theme.primary,
                        theme.primary_foreground,
                        pill.title.to_owned(),
                    ),
                    PillState::Done => (
                        theme.muted,
                        theme.success,
                        format!("\u{2713} {}", pill.title),
                    ),
                    PillState::Todo => (theme.muted, theme.muted_foreground, pill.title.to_owned()),
                };
                div()
                    .px_2()
                    .py_0p5()
                    .rounded_full()
                    .text_xs()
                    .bg(background)
                    .text_color(color)
                    .when(pill.state == PillState::Now, |d| {
                        d.font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    })
                    .child(label)
            }))
    }

    /// The bottom bar: Back (or "Not now"), a note, and the main button.
    fn footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let model = &self.model;
        let note = model.note.clone();
        let (note_text, note_color) = note
            .map_or((String::new(), cx.theme().muted_foreground), |n| {
                (n.text, tone_color(n.tone, cx))
            });
        h_flex()
            .w_full()
            .flex_none()
            .gap_3()
            .px_8()
            .py_3()
            .items_center()
            .border_t_1()
            .border_color(cx.theme().border)
            .child(div().child(if model.back_visible() {
                Button::new("back")
                    .label("Back")
                    .on_click(cx.listener(|this, _, window, cx| {
                        let action = this.model.back();
                        this.run(action, window, cx);
                    }))
                    .into_any_element()
            } else if model.not_now_visible() {
                Button::new("not-now")
                    .ghost()
                    .label("Not now")
                    .on_click(cx.listener(|this, _, window, cx| {
                        let action = this.model.not_now();
                        this.run(action, window, cx);
                    }))
                    .into_any_element()
            } else {
                div().into_any_element()
            }))
            .child(
                div()
                    .flex_1()
                    .text_sm()
                    .text_color(note_color)
                    .child(note_text),
            )
            .child(
                Button::new("next")
                    .primary()
                    .label(model.next_label())
                    .disabled(!model.next_enabled())
                    .on_click(cx.listener(|this, _, window, cx| {
                        let action = this.model.next();
                        this.run(action, window, cx);
                    })),
            )
    }

    /// The step on screen.
    fn step_view(&mut self, cx: &mut Context<Self>) -> AnyElement {
        match self.model.step() {
            Some(StepId::Welcome) => self.welcome(cx),
            Some(StepId::Key) => self.key(cx),
            Some(StepId::Models) => self.models(cx),
            Some(StepId::Microphone) => self.microphone(cx),
            Some(StepId::Wake) => self.wake(cx),
            Some(StepId::Voice) => self.voice(cx),
            Some(StepId::Microsoft) => self.microsoft(cx),
            Some(StepId::Login) => self.login(cx),
            Some(StepId::Done) => self.done(cx),
            None => div().into_any_element(),
        }
    }

    // ----- the steps -----

    fn welcome(&self, cx: &App) -> AnyElement {
        let Some(init) = self.model.init() else {
            return div().into_any_element();
        };
        let place = if init.windows {
            "system tray"
        } else {
            "menu bar"
        };
        v_flex()
            .child(heading(format!("Hi, I\u{2019}m {}.", init.name)))
            .child(paragraph(format!(
                "I am a voice assistant. I live in your {place}. Say \u{201C}{}\u{201D}, ask me \
                 something, and I answer out loud.",
                init.wake_phrase
            )))
            .child(
                card(cx).child(div().line_height(gpui_kit::relative(1.5)).child(
                    "Privacy: your voice is turned into words on this computer. Only \
                             those words are sent to the AI service you choose, and your key \
                             stays on this computer.",
                )),
            )
            .child(div().h_3())
            .child(paragraph(
                "Setup takes about five minutes. Most of it is waiting for a download. You can \
                 stop at any time and carry on later.",
            ))
            .into_any_element()
    }

    fn key(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(init) = self.model.init() else {
            return div().into_any_element();
        };
        let name = if init.provider_name.is_empty() {
            "your AI service".to_owned()
        } else {
            init.provider_name.clone()
        };
        let keystore = init.keystore.clone();
        let has_page = init.has_key_page;
        let saved = !self.model.needs_key();
        v_flex()
            .child(heading(format!("{name} key")))
            .child(paragraph(format!(
                "I need an API key to think. A key is like a password for {name}. Make one on \
                 their website (it opens in your browser), copy it, and paste it here."
            )))
            .child(muted(
                format!("Your key is kept in {keystore}. It never shows on screen again."),
                cx,
            ))
            .child(
                div()
                    .min_h(px(24.0))
                    .text_color(cx.theme().success)
                    .child(if saved {
                        "A key is already saved. You can leave it, or paste a new one."
                    } else {
                        ""
                    }),
            )
            .child(
                h_flex().pb_3().child(
                    Button::new("get-key")
                        .label("Get a key")
                        .disabled(!has_page)
                        .on_click(cx.listener(|this, _, _, _| {
                            this.send(this.model.key_page());
                        })),
                ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&self.key_input).mask_toggle()),
                    )
                    .child(
                        Button::new("save-key")
                            .primary()
                            .label("Save key")
                            .disabled(self.model.key.checking)
                            .on_click(cx.listener(|this, _, window, cx| this.save_key(window, cx))),
                    ),
            )
            .child(div().h_2())
            .child(status(self.model.key.message.as_ref(), true, cx))
            .into_any_element()
    }

    fn models(&self, cx: &mut Context<Self>) -> AnyElement {
        let downloads = &self.model.downloads;
        let rows = downloads.rows.iter().enumerate().map(|(i, m)| {
            let (label, tone) = m.state_label();
            v_flex()
                .gap_1()
                .py_2()
                .when(i > 0, |d| d.border_t_1().border_color(cx.theme().border))
                .child(
                    h_flex()
                        .justify_between()
                        .child(
                            v_flex().child(m.label.clone()).child(
                                div()
                                    .text_sm()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(m.size.clone()),
                            ),
                        )
                        .child(div().text_color(tone_color(tone, cx)).child(label)),
                )
                .child(bar(SharedString::from(format!("model-{i}")), m.fill()))
        });
        let total = downloads.total_fill();
        v_flex()
            .child(heading("Downloads"))
            .child(paragraph(downloads.lead()))
            .child(card(cx).gap_1().children(rows))
            .child(
                h_flex()
                    .pt_3()
                    .gap_3()
                    .items_center()
                    .child(
                        Button::new("download")
                            .primary()
                            .label(downloads.button_label())
                            .disabled(!downloads.button_enabled())
                            .on_click(cx.listener(|this, _, _, cx| {
                                let request = this.model.download();
                                this.send(request);
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .flex_1()
                            .child(bar("total", total))
                            .when(!downloads.running, |d| d.invisible()),
                    )
                    .child(
                        div()
                            .w_12()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .when(!downloads.running, |d| d.invisible())
                            .child(format!("{total:.0}%")),
                    ),
            )
            .child(div().h_2())
            .child(status(downloads.message.as_ref(), true, cx))
            .into_any_element()
    }

    fn microphone(&self, cx: &mut Context<Self>) -> AnyElement {
        let mic = &self.model.mic;
        v_flex()
            .child(heading("Microphone"))
            .child(paragraph(
                "Let me check that I can hear you. Your computer may ask if I can use the \
                 microphone. Please say yes.",
            ))
            .child(
                card(cx)
                    .child(muted_label("Microphone", cx))
                    .child(
                        Select::new(&self.mic_select)
                            .disabled(mic.testing)
                            .placeholder(DEFAULT_MIC),
                    )
                    .child(div().pt_2().child(bar("level", self.model.level * 100.0)))
                    .child(
                        h_flex().child(
                            Button::new("test-mic")
                                .primary()
                                .label(if mic.tried {
                                    "Test again"
                                } else {
                                    "Test microphone"
                                })
                                .disabled(mic.testing)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    let requests = this.model.test_mic();
                                    this.send_all(requests);
                                    this.settle(window, cx);
                                })),
                        ),
                    )
                    .child(status(mic.message.as_ref(), true, cx)),
            )
            .into_any_element()
    }

    fn wake(&self, cx: &mut Context<Self>) -> AnyElement {
        let wake = &self.model.wake;
        let phrase = self.model.wake_phrase().to_owned();
        let busy = wake.busy();
        let training = wake.training.clone().map(|t| {
            card(cx)
                .child(quote(t.prompt, cx))
                .child(status(t.note.as_ref(), false, cx))
        });
        v_flex()
            .child(heading(format!("Say \u{201C}{phrase}\u{201D}")))
            .child(paragraph(
                "This is how you wake me up. Press the button, then say it the way you normally \
                 would.",
            ))
            .child(
                card(cx)
                    .child(bar("level", self.model.level * 100.0))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("wake-test")
                                    .primary()
                                    .label(if wake.tried {
                                        "Try again"
                                    } else {
                                        "Try it now"
                                    })
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let request = this.model.wake_test();
                                        this.send(request);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("wake-train")
                                    .label("Train for my voice")
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let request = this.model.wake_train();
                                        this.send(request);
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(status(wake.message.as_ref(), true, cx)),
            )
            .child(div().h_3())
            .child(muted(
                "If I do not understand you well, \u{201C}Train for my voice\u{201D} makes me \
                 listen for how you say it. If I am already running, I might answer you too.",
                cx,
            ))
            .children(training)
            .into_any_element()
    }

    fn voice(&self, cx: &mut Context<Self>) -> AnyElement {
        let voice = &self.model.voice;
        let (intro, tone) = self.model.voice_intro();
        let busy = voice.busy();
        let start_label = if voice.has_voice {
            "Teach me again"
        } else {
            "Start"
        };
        let panel = voice.panel_visible().then(|| {
            let count = voice.sentence.as_ref().map(|s| {
                format!(
                    "Sentence {} of {}{}",
                    s.number,
                    s.total,
                    if s.again { " (again)" } else { "" }
                )
            });
            card(cx)
                .child(
                    div()
                        .min_h(px(20.0))
                        .text_color(cx.theme().muted_foreground)
                        .child(count.unwrap_or_default()),
                )
                .child(bar("sentences", voice.progress))
                .child(quote(
                    voice
                        .sentence
                        .as_ref()
                        .map(|s| format!("\u{201C}{}\u{201D}", s.quote))
                        .unwrap_or_default(),
                    cx,
                ))
                .child(bar("level", self.model.level * 100.0))
                .child(
                    h_flex().child(
                        Button::new("record")
                            .primary()
                            .label("Record this sentence")
                            .disabled(!voice.record_enabled())
                            .when(!voice.record_visible(), |d| d.invisible())
                            .loading(voice.phase == VoicePhase::Recording)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let request = this.model.enroll_go();
                                this.send(request);
                                cx.notify();
                            })),
                    ),
                )
                .child(status(voice.message.as_ref(), false, cx))
        });
        v_flex()
            .child(heading("Your voice"))
            .child(
                div()
                    .pb_3()
                    .line_height(gpui_kit::relative(1.5))
                    .text_color(tone_color(tone, cx))
                    .child(intro),
            )
            .child(
                h_flex()
                    .gap_2()
                    .pb_4()
                    .child(
                        Button::new("enroll")
                            .primary()
                            .label(start_label)
                            .disabled(busy || voice.forgetting)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let request = this.model.enroll_start();
                                this.send(request);
                                cx.notify();
                            })),
                    )
                    .child(if busy {
                        Button::new("enroll-stop")
                            .label("Stop")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let request = this.model.enroll_stop();
                                this.send(request);
                                cx.notify();
                            }))
                            .into_any_element()
                    } else if voice.has_voice {
                        Button::new("forget")
                            .danger()
                            .label("Forget my voice")
                            .disabled(voice.forgetting)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let request = this.model.forget_voice();
                                this.send(request);
                                cx.notify();
                            }))
                            .into_any_element()
                    } else {
                        div().into_any_element()
                    }),
            )
            .children(panel)
            .child(if busy {
                div().into_any_element()
            } else {
                status(voice.message.as_ref(), false, cx).into_any_element()
            })
            .into_any_element()
    }

    // TODO(windows): the Microsoft step is only in the list on Windows (`plan` adds it there).
    // It is drawn the same on both systems but has not been tried on Windows yet: the code box,
    // the sign-in page opening and the saved-account text all need a check there.
    fn microsoft(&self, cx: &mut Context<Self>) -> AnyElement {
        let ms = &self.model.microsoft;
        let code = ms.code.clone().map(|code| {
            card(cx)
                .child("Open the Microsoft page and type this code:")
                .child(
                    div()
                        .text_2xl()
                        .font_weight(gpui_kit::FontWeight::BOLD)
                        .child(code.code),
                )
                .child(
                    h_flex().child(
                        Button::new("ms-open-device")
                            .label("Open the Microsoft page")
                            .on_click(cx.listener(|this, _, _, _| {
                                this.send(Some(Request::OpenLink {
                                    link: Link::MicrosoftDevice,
                                }));
                            })),
                    ),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(format!(
                            "I wait here. The code works for {} minutes.",
                            code.minutes
                        )),
                )
        });
        v_flex()
            .child(heading("Microsoft account"))
            .child(paragraph(
                "Optional. Sign in and I can use your calendar, contacts, reminders and notes. \
                 I never see your password.",
            ))
            .child(muted(
                "You need a free app registration from Microsoft first. It gives you an \
                 Application (client) ID.",
                cx,
            ))
            .child(
                h_flex()
                    .gap_2()
                    .pb_3()
                    .child(
                        Button::new("ms-apps")
                            .label("Open Microsoft\u{2019}s page")
                            .on_click(cx.listener(|this, _, _, _| {
                                this.send(Some(Request::OpenLink {
                                    link: Link::MicrosoftApps,
                                }));
                            })),
                    )
                    .child(
                        Button::new("ms-help")
                            .link()
                            .label("How do I do this?")
                            .on_click(cx.listener(|this, _, _, _| {
                                this.send(Some(Request::OpenLink { link: Link::Help }));
                            })),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.client_input)))
                    .child(
                        Button::new("ms-sign-in")
                            .primary()
                            .label(if ms.signed_in {
                                "Sign in again"
                            } else {
                                "Sign in"
                            })
                            .disabled(ms.signing_in)
                            .on_click(cx.listener(|this, _, _, cx| this.sign_in(cx))),
                    ),
            )
            .child(div().h_2())
            .child(status(ms.message.as_ref(), false, cx))
            .children(code)
            .into_any_element()
    }

    fn login(&self, cx: &mut Context<Self>) -> AnyElement {
        let name = self
            .model
            .init()
            .map(|i| i.name.clone())
            .unwrap_or_default();
        v_flex()
            .child(heading("Start at login"))
            .child(paragraph(
                "Should I start by myself when you log in to this computer? Then I am always \
                 ready.",
            ))
            .child(
                card(cx).child(
                    Checkbox::new("login-box")
                        .label(format!("Start {name} when I log in"))
                        .checked(self.model.login)
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            this.model.login = *checked;
                            cx.notify();
                        })),
                ),
            )
            .into_any_element()
    }

    fn done(&self, cx: &App) -> AnyElement {
        let Some(init) = self.model.init() else {
            return div().into_any_element();
        };
        let place = if init.windows {
            "system tray"
        } else {
            "menu bar"
        };
        let tips = [
            format!(
                "Say \u{201C}{}\u{201D} and then ask. For example: \u{201C}What is the weather today?\u{201D}",
                init.wake_phrase
            ),
            format!("Or press {} and talk.", init.hotkey),
            format!("Or click my icon in the {place}."),
            "Say \u{201C}Stop\u{201D} when you want me to be quiet.".to_owned(),
        ];
        v_flex()
            .child(heading("You are all set."))
            .child(paragraph("Here is how to talk to me:"))
            .child(
                v_flex()
                    .gap_2()
                    .pb_4()
                    .children(tips.into_iter().map(|tip| {
                        h_flex()
                            .gap_2()
                            .items_start()
                            .child(
                                div()
                                    .text_color(cx.theme().muted_foreground)
                                    .child("\u{2022}"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .line_height(gpui_kit::relative(1.5))
                                    .child(tip),
                            )
                    })),
            )
            .child(
                div()
                    .text_color(cx.theme().muted_foreground)
                    .child("You can change everything later: choose Settings in my menu."),
            )
            .into_any_element()
    }
}

fn muted_label(text: &'static str, cx: &App) -> Div {
    div()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
        .child(text)
}
