//! The Settings window, drawn with gpui.
//!
//! [`SettingsView`] is a thin layer: the state and every decision live in
//! [`SettingsModel`](super::settings_model::SettingsModel) (tested without a screen), and the
//! work behind the buttons is [`Backend`]. This file lays the model out as pages of grouped
//! rows (gpui-component's settings layout) with a Save bar at the bottom, and turns clicks into
//! [`Request`]s.
//!
//! The window exists only while it is open: closing it drops the view and everything it holds.

use std::rc::Rc;

use anyhow::Result;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::setting::{
    SelectIndex, SettingField, SettingGroup, SettingItem, SettingPage, Settings,
};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Theme, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Axis, Bounds, Context, Entity, IntoElement, ParentElement as _, Render,
    SharedString, Styled as _, TitlebarOptions, Window, WindowBounds, WindowOptions, div, px, size,
};

use super::Requester;
use super::events::GuiEvent;
use super::protocol::{GuiKind, Link, Request, Secret};
use super::settings::SettingsForm;
use super::settings_model::{Brain, SettingsModel, Tone, choice_id, parse_choice};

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
            window_min_size: Some(size(px(660.), px(480.))),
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

/// The view inside the window.
pub(super) struct SettingsView {
    model: Entity<SettingsModel>,
    backend: Rc<dyn Requester>,
    /// The page shown first (the sidebar's order).
    first_page: usize,
}

impl SettingsView {
    pub(super) fn new(
        backend: Rc<dyn Requester>,
        first_page: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Theme::sync_system_appearance(Some(window), cx);
        window
            .observe_window_appearance(|window, cx| {
                Theme::sync_system_appearance(Some(window), cx);
            })
            .detach();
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
            first_page,
        }
    }

    pub(super) fn on_event(&mut self, event: GuiEvent, cx: &mut Context<Self>) {
        self.model.update(cx, |model, cx| {
            model.apply(event);
            cx.notify();
        });
    }
}

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (fatal, ready) = {
            let model = self.model.read(cx);
            (model.fatal.clone(), model.init().is_some())
        };
        let body = if let Some(why) = fatal {
            centered(why, cx).into_any_element()
        } else if !ready {
            centered("Loading\u{2026}".to_owned(), cx).into_any_element()
        } else {
            let pages = pages(&self.model, &self.backend, cx);
            div()
                .flex_1()
                .min_h_0()
                .child(
                    Settings::new("emily-settings")
                        .pages(pages)
                        .default_selected_index(SelectIndex {
                            page_ix: self.first_page,
                            group_ix: None,
                        }),
                )
                .into_any_element()
        };
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(body)
            .child(footer(&self.model, &self.backend, cx))
    }
}

fn centered(text: String, cx: &App) -> impl IntoElement {
    div()
        .flex_1()
        .flex()
        .items_center()
        .justify_center()
        .text_color(cx.theme().muted_foreground)
        .child(text)
}

/// The bar at the bottom: the status line, Close and Save.
fn footer(
    model: &Entity<SettingsModel>,
    backend: &Rc<dyn Requester>,
    cx: &App,
) -> impl IntoElement {
    let state = model.read(cx);
    let status_color = match state.status.tone {
        Tone::Muted => cx.theme().muted_foreground,
        Tone::Good => cx.theme().success,
        Tone::Warn => cx.theme().warning,
        Tone::Bad => cx.theme().danger,
    };
    let save_enabled = state.can_save();
    let status = state.status.text.clone();
    let (model, backend) = (model.clone(), Rc::clone(backend));
    h_flex()
        .w_full()
        .gap_3()
        .px_5()
        .py_3()
        .items_center()
        .border_t_1()
        .border_color(cx.theme().border)
        .child(
            Button::new("close")
                .label("Close")
                .on_click(|_, window, _| window.remove_window()),
        )
        .child(
            div()
                .flex_1()
                .text_sm()
                .text_color(status_color)
                .child(status),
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

// ----- binding rows to the form -----

/// A switch bound to a yes/no value of the form.
fn switch(
    model: &Entity<SettingsModel>,
    get: fn(&SettingsForm) -> bool,
    set: fn(&mut SettingsForm, bool),
) -> SettingField<bool> {
    let (reader, writer) = (model.clone(), model.clone());
    SettingField::switch(
        move |cx| get(&reader.read(cx).form),
        move |value, cx| edit(&writer, cx, |form| set(form, value)),
    )
}

/// A text box bound to a text value of the form.
fn text(
    model: &Entity<SettingsModel>,
    get: fn(&SettingsForm) -> &str,
    set: fn(&mut SettingsForm, String),
) -> SettingField<SharedString> {
    let (reader, writer) = (model.clone(), model.clone());
    SettingField::input(
        move |cx| SharedString::from(get(&reader.read(cx).form).to_owned()),
        move |value, cx| edit(&writer, cx, |form| set(form, value.to_string())),
    )
}

/// A drop-down bound to a value of the form. `options` are (stored value, label).
fn dropdown(
    model: &Entity<SettingsModel>,
    options: Vec<(String, String)>,
    get: impl Fn(&SettingsForm) -> String + 'static,
    set: impl Fn(&mut SettingsForm, &str) + 'static,
) -> SettingField<SharedString> {
    let (reader, writer) = (model.clone(), model.clone());
    SettingField::dropdown(
        options
            .into_iter()
            .map(|(value, label)| (SharedString::from(value), SharedString::from(label)))
            .collect(),
        move |cx| SharedString::from(get(&reader.read(cx).form)),
        move |value, cx| edit(&writer, cx, |form| set(form, &value)),
    )
}

/// Change the form and redraw.
fn edit(model: &Entity<SettingsModel>, cx: &mut App, change: impl FnOnce(&mut SettingsForm)) {
    model.update(cx, |m, cx| {
        change(&mut m.form);
        cx.notify();
    });
}

/// A drop-down of the values an enum can have in the config.
fn enum_dropdown<T>(
    model: &Entity<SettingsModel>,
    options: &[(&str, &str)],
    get: fn(&SettingsForm) -> T,
    set: fn(&mut SettingsForm, T),
) -> SettingField<SharedString>
where
    T: serde::Serialize + serde::de::DeserializeOwned + 'static,
{
    dropdown(
        model,
        options
            .iter()
            .map(|(v, l)| ((*v).to_owned(), (*l).to_owned()))
            .collect(),
        move |form| choice_id(&get(form)),
        move |form, id| {
            if let Some(choice) = parse_choice(id) {
                set(form, choice);
            }
        },
    )
}

/// A slider with its value shown beside it.
fn slider(
    model: &Entity<SettingsModel>,
    id: &'static str,
    range: (f32, f32, f32),
    get: fn(&SettingsForm) -> f32,
    set: fn(&mut SettingsForm, f32),
    describe: fn(f32) -> String,
) -> SettingField<SharedString> {
    let model = model.clone();
    SettingField::render(move |_, window, cx| {
        let current = get(&model.read(cx).form);
        let state = window.use_keyed_state(id, cx, |_, cx| {
            let state = cx.new(|_| {
                SliderState::new()
                    .min(range.0)
                    .max(range.1)
                    .step(range.2)
                    .default_value(current)
            });
            let writer = model.clone();
            let subscription = cx.subscribe(&state, move |_, _, event: &SliderEvent, cx| {
                if let SliderEvent::Change(value) = event {
                    let value = value.start();
                    edit(&writer, cx, |form| set(form, value));
                }
            });
            (state, subscription)
        });
        h_flex()
            .w_64()
            .gap_3()
            .items_center()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Slider::new(&state.read(cx).0)),
            )
            .child(
                div()
                    .w_16()
                    .flex_none()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(describe(current)),
            )
    })
}

/// A button as the control of a row.
fn action(
    id: &'static str,
    label: impl Into<SharedString> + Clone + 'static,
    run: impl Fn(&mut App) + Clone + 'static,
) -> SettingField<SharedString> {
    SettingField::render(move |_, _, _| {
        let run = run.clone();
        Button::new(id)
            .label(label.clone())
            .on_click(move |_, _, cx| run(cx))
    })
}

/// A row that only has a button.
fn button_row(
    title: &str,
    description: impl Into<SharedString>,
    id: &'static str,
    label: impl Into<SharedString> + Clone + 'static,
    run: impl Fn(&mut App) + Clone + 'static,
) -> SettingItem {
    SettingItem::new(title.to_owned(), action(id, label, run)).description(description.into())
}

/// A button that sends one request.
fn request_row(
    backend: &Rc<dyn Requester>,
    title: &str,
    description: impl Into<SharedString>,
    id: &'static str,
    label: impl Into<SharedString> + Clone + 'static,
    request: fn() -> Request,
) -> SettingItem {
    let backend = Rc::clone(backend);
    button_row(title, description, id, label, move |_| {
        backend.request(GuiKind::Settings, request());
    })
}

/// A button that opens the Setup window at a step.
fn setup_row(
    backend: &Rc<dyn Requester>,
    title: &str,
    description: impl Into<SharedString>,
    id: &'static str,
    label: impl Into<SharedString> + Clone + 'static,
    step: &'static str,
) -> SettingItem {
    let backend = Rc::clone(backend);
    button_row(title, description, id, label, move |_| {
        backend.request(
            GuiKind::Settings,
            Request::OpenSetup {
                step: Some(step.to_owned()),
            },
        );
    })
}

// ----- an API key -----

/// A masked box, a Save button and the answer, for the key of `provider`.
fn key_row(
    model: &Entity<SettingsModel>,
    backend: &Rc<dyn Requester>,
    provider: String,
    label: String,
    ready: bool,
) -> SettingItem {
    let (model, backend) = (model.clone(), Rc::clone(backend));
    let title = format!("{label} key");
    SettingItem::new(
        title,
        SettingField::render(move |_, window, cx| {
            let input = window.use_keyed_state(
                SharedString::from(format!("key-{provider}")),
                cx,
                |window, cx| {
                    InputState::new(window, cx)
                        .masked(true)
                        .placeholder("Paste a new key")
                },
            );
            let note = model
                .read(cx)
                .key_note
                .clone()
                .filter(|(who, _)| *who == provider);
            let (button_label, id) = if ready {
                ("Replace key", "replace-key")
            } else {
                ("Save key", "save-key")
            };
            let submit = {
                let (backend, provider, input) =
                    (Rc::clone(&backend), provider.clone(), input.clone());
                move |window: &mut Window, cx: &mut App| {
                    let typed = input.read(cx).value().to_string();
                    if typed.trim().is_empty() {
                        return;
                    }
                    backend.request(
                        GuiKind::Settings,
                        Request::SaveKey {
                            provider: provider.clone(),
                            key: Secret::new(typed),
                        },
                    );
                    // The key goes to the key store; it must not stay on the screen.
                    input.update(cx, |input, cx| input.set_value("", window, cx));
                }
            };
            v_flex()
                .w_full()
                .gap_2()
                .child(
                    h_flex()
                        .gap_2()
                        .child(div().flex_1().child(Input::new(&input).mask_toggle()))
                        .child(
                            Button::new(id)
                                .label(button_label)
                                .on_click(move |_, window, cx| submit(window, cx)),
                        ),
                )
                .child(match note {
                    Some((_, outcome)) => div()
                        .text_sm()
                        .text_color(if outcome.ok {
                            cx.theme().success
                        } else {
                            cx.theme().danger
                        })
                        .child(outcome.message)
                        .into_any_element(),
                    None => div()
                        .text_sm()
                        .text_color(if ready {
                            cx.theme().success
                        } else {
                            cx.theme().warning
                        })
                        .child(if ready { "Key saved" } else { "No key yet" })
                        .into_any_element(),
                })
        }),
    )
    .description("Stored in the system key store, never in the config file.")
    .layout(Axis::Vertical)
}

// ----- the pages -----

fn pages(model: &Entity<SettingsModel>, backend: &Rc<dyn Requester>, cx: &App) -> Vec<SettingPage> {
    vec![
        general_page(model, backend, cx),
        listening_page(model, backend, cx),
        voice_page(model, backend, cx),
        abilities_page(model, backend, cx),
        brain_page(model, backend, cx),
        computer_page(model, backend, cx),
    ]
}

fn general_page(
    model: &Entity<SettingsModel>,
    backend: &Rc<dyn Requester>,
    cx: &App,
) -> SettingPage {
    let init = model.read(cx).init().cloned();
    let wake_phrase = init.map(|i| i.wake_phrase).unwrap_or_default();
    let (pick, open) = (Rc::clone(backend), Rc::clone(backend));
    let login = {
        let (reader, writer) = (model.clone(), model.clone());
        SettingField::switch(
            move |cx| reader.read(cx).login,
            move |value, cx| {
                writer.update(cx, |m, cx| {
                    m.login = value;
                    cx.notify();
                });
            },
        )
    };
    SettingPage::new("General")
        .default_open(true)
        .group(
            SettingGroup::new()
                .title("You")
                .description("To change the wake phrase, use the config file.")
                .item(
                    SettingItem::new("My name", text(model, |f| &f.name, |f, v| f.name = v))
                        .description(format!(
                            "What I call myself. Wake phrase: \u{201C}{wake_phrase}\u{201D}."
                        )),
                )
                .item(
                    SettingItem::new(
                        "Where you live",
                        text(model, |f| &f.home_location, |f, v| f.home_location = v),
                    )
                    .description("Used for the weather, for example London."),
                ),
        )
        .group(
            SettingGroup::new()
                .title("Files")
                .item(
                    SettingItem::new(
                        "Workspace folder",
                        text(model, |f| &f.workspace, |f, v| f.workspace = v),
                    )
                    .description("The only folder where I may read and write your files."),
                )
                .item(button_row(
                    "Choose a folder",
                    "Pick the workspace folder in a dialog.",
                    "pick-folder",
                    "Choose\u{2026}",
                    move |_| pick.request(GuiKind::Settings, Request::PickFolder),
                ))
                .item(button_row(
                    "Open the folder",
                    "Show it in the file manager.",
                    "open-workspace",
                    "Open",
                    move |_| open.request(GuiKind::Settings, Request::OpenWorkspace),
                )),
        )
        .group(
            SettingGroup::new().title("Startup").item(
                SettingItem::new("Start Emily when I log in", login)
                    .description("Emily waits in the menu bar after you log in."),
            ),
        )
}

fn listening_page(
    model: &Entity<SettingsModel>,
    backend: &Rc<dyn Requester>,
    cx: &App,
) -> SettingPage {
    let wake_phrase = model
        .read(cx)
        .init()
        .map(|i| i.wake_phrase.clone())
        .unwrap_or_default();
    let listen = [
        ("wake", format!("Listen for \u{201C}{wake_phrase}\u{201D}")),
        ("click", "Only when I click or use the shortcut".to_owned()),
        ("off", "Off".to_owned()),
    ];
    let listen: Vec<(&str, &str)> = listen.iter().map(|(a, b)| (*a, b.as_str())).collect();
    SettingPage::new("Listening").group(
        SettingGroup::new()
            .title("Waking me up")
            .item(SettingItem::new(
                "How should I listen?",
                enum_dropdown(model, &listen, |f| f.mode, |f, v| f.mode = v),
            ))
            .item(
                SettingItem::new(
                    "Wake word sensitivity",
                    slider(
                        model,
                        "wake-sensitivity",
                        (0.0, 1.0, 0.05),
                        |f| f.wake_sensitivity,
                        |f, v| f.wake_sensitivity = v,
                        |v| {
                            if v < 0.34 {
                                "Careful"
                            } else if v < 0.67 {
                                "Normal"
                            } else {
                                "Easy"
                            }
                            .to_owned()
                        },
                    ),
                )
                .description("Higher wakes me more easily, with more mistakes."),
            )
            .item(
                SettingItem::new("Shortcut", text(model, |f| &f.hotkey, |f, v| f.hotkey = v))
                    .description("For example Alt+Space or Ctrl+Shift+K."),
            )
            .item(SettingItem::new(
                "Shortcut works like",
                enum_dropdown(
                    model,
                    &[
                        ("hold", "Hold to talk"),
                        ("toggle", "Press once, press again"),
                    ],
                    |f| f.hotkey_mode,
                    |f, v| f.hotkey_mode = v,
                ),
            ))
            .item(SettingItem::new(
                "Show the floating orb while I talk",
                switch(model, |f| f.overlay, |f, v| f.overlay = v),
            ))
            .item(request_row(
                backend,
                "Train the wake word",
                format!("Teach me how you say \u{201C}{wake_phrase}\u{201D}."),
                "train-wake",
                "Train\u{2026}",
                || Request::TrainWake,
            )),
    )
}

fn voice_page(model: &Entity<SettingsModel>, backend: &Rc<dyn Requester>, cx: &App) -> SettingPage {
    let state = model.read(cx);
    let voices = state.init().map(|i| i.voices.clone()).unwrap_or_default();
    let has_voice = state.init().is_some_and(|i| i.has_voice);
    let current_voice = state.form.voice.clone();
    let current_mic = state.form.input_device.clone();
    let mut mics = vec![(String::new(), "Default microphone".to_owned())];
    mics.extend(state.mics.iter().map(|m| (m.clone(), m.clone())));
    if !current_mic.is_empty() && !state.mics.contains(&current_mic) {
        mics.push((current_mic.clone(), current_mic));
    }
    let voice_field = if voices.is_empty() {
        text(model, |f| &f.voice, |f, v| f.voice = v)
    } else {
        let mut options: Vec<(String, String)> =
            voices.into_iter().map(|v| (v.id, v.label)).collect();
        if !options.iter().any(|(id, _)| *id == current_voice) {
            options.push((current_voice.clone(), current_voice));
        }
        dropdown(
            model,
            options,
            |f| f.voice.clone(),
            |f, v| f.voice = v.to_owned(),
        )
    };
    SettingPage::new("Voice")
        .group(
            SettingGroup::new()
                .title("My voice")
                .item(SettingItem::new("Voice", voice_field))
                .item(SettingItem::new(
                    "Speaking speed",
                    slider(
                        model,
                        "speed",
                        (0.5, 2.0, 0.05),
                        |f| f.speed,
                        |f, v| f.speed = v,
                        |v| format!("{v:.2}\u{d7}"),
                    ),
                )),
        )
        .group(
            SettingGroup::new()
                .title("Hearing you")
                .item(SettingItem::new(
                    "Microphone",
                    dropdown(
                        model,
                        mics,
                        |f| f.input_device.clone(),
                        |f, v| f.input_device = v.to_owned(),
                    ),
                ))
                .item(
                    SettingItem::new(
                        "Only listen to my voice",
                        switch(model, |f| f.only_my_voice, |f, v| f.only_my_voice = v),
                    )
                    .description(if has_voice {
                        "Your voice is saved."
                    } else {
                        "Teach me your voice first, or this switch does nothing useful."
                    }),
                )
                .item(setup_row(
                    backend,
                    "Teach me my voice",
                    "I learn how you sound from a few sentences.",
                    "teach-voice",
                    if has_voice {
                        "Teach again\u{2026}"
                    } else {
                        "Teach me\u{2026}"
                    },
                    "voice",
                )),
        )
}

fn abilities_page(
    model: &Entity<SettingsModel>,
    backend: &Rc<dyn Requester>,
    cx: &App,
) -> SettingPage {
    let (search, keystore) = {
        let state = model.read(cx);
        (
            state.form.web_search,
            state.init().map(|i| i.keystore.clone()).unwrap_or_default(),
        )
    };
    let _ = keystore;
    let tool =
        |title: &'static str, get: fn(&SettingsForm) -> bool, set: fn(&mut SettingsForm, bool)| {
            SettingItem::new(title, switch(model, get, set))
        };
    let mut commands = SettingGroup::new()
        .title("Search and commands")
        .item(SettingItem::new(
            "Web search",
            enum_dropdown(
                model,
                &[
                    ("duck_duck_go", "DuckDuckGo (free, no key)"),
                    ("tavily", "Tavily (needs a key)"),
                    ("brave", "Brave Search (needs a key)"),
                    ("none", "No web search"),
                ],
                |f| f.web_search,
                |f, v| f.web_search = v,
            ),
        ))
        .item(
            SettingItem::new(
                "Commands in the terminal",
                enum_dropdown(
                    model,
                    &[
                        ("confirm", "Ask me before anything that changes things"),
                        ("read_only", "Only commands that read, never change"),
                        ("off", "Never run commands"),
                    ],
                    |f| f.run_command,
                    |f, v| f.run_command = v,
                ),
            )
            .description("Safe ones run at once in the first choice."),
        )
        .item(
            SettingItem::new(
                "Do what I say without asking",
                switch(model, |f| f.trust, |f, v| f.trust = v),
            )
            .description("I still ask before sending messages or paying."),
        );
    // The key row goes last: the rows before it keep their place when it comes and goes.
    let key_service = match search {
        emily_core::config::SearchProvider::Tavily => Some(("tavily", "Tavily")),
        emily_core::config::SearchProvider::Brave => Some(("brave", "Brave Search")),
        _ => None,
    };
    let mut page = SettingPage::new("What I may do").group(
        SettingGroup::new()
            .title("What I may do")
            .description("Switch off anything you do not want me to use.")
            .items([
                tool("Weather", |f| f.tools.weather, |f, v| f.tools.weather = v),
                tool(
                    "Stock prices",
                    |f| f.tools.stocks,
                    |f, v| f.tools.stocks = v,
                ),
                tool(
                    "Read web pages",
                    |f| f.tools.fetch_url,
                    |f, v| f.tools.fetch_url = v,
                ),
                tool(
                    "Files in my workspace folder",
                    |f| f.tools.files,
                    |f, v| f.tools.files = v,
                ),
                tool(
                    "Battery, memory and disk",
                    |f| f.tools.system_status,
                    |f, v| f.tools.system_status = v,
                ),
                tool(
                    "Calendar, reminders, notes and mail drafts",
                    |f| f.tools.mac_apps,
                    |f, v| f.tools.mac_apps = v,
                ),
                tool(
                    "Timers and alarms",
                    |f| f.tools.timers,
                    |f, v| f.tools.timers = v,
                ),
                tool(
                    "Calculator and units",
                    |f| f.tools.calculator,
                    |f, v| f.tools.calculator = v,
                ),
                tool(
                    "Currency rates",
                    |f| f.tools.exchange_rates,
                    |f, v| f.tools.exchange_rates = v,
                ),
            ]),
    );
    if let Some((id, label)) = key_service {
        let ready = model.read(cx).search_key_ready(id);
        commands = commands.item(key_row(
            model,
            backend,
            id.to_owned(),
            label.to_owned(),
            ready,
        ));
    }
    page = page.group(commands);
    page
}

fn brain_page(model: &Entity<SettingsModel>, backend: &Rc<dyn Requester>, cx: &App) -> SettingPage {
    SettingPage::new("My brain")
        .description("Two AI models: a quick one for talking, and a stronger one for hard jobs.")
        .group(brain_group(model, backend, cx, Brain::Fast, "For talking"))
        .group(brain_group(
            model,
            backend,
            cx,
            Brain::Smart,
            "For hard jobs",
        ))
}

fn brain_group(
    model: &Entity<SettingsModel>,
    backend: &Rc<dyn Requester>,
    cx: &App,
    which: Brain,
    title: &'static str,
) -> SettingGroup {
    let state = model.read(cx);
    let provider = state.choice(which).provider.clone();
    let mut options: Vec<(String, String)> = state
        .init()
        .map(|i| {
            i.providers
                .iter()
                .map(|p| (p.id.clone(), p.label.clone()))
                .collect()
        })
        .unwrap_or_default();
    if !options.iter().any(|(id, _)| *id == provider) {
        options.push((provider.clone(), provider.clone()));
    }
    let info = state.provider(&provider).cloned();
    let writer = model.clone();
    let provider_field = {
        let reader = model.clone();
        SettingField::dropdown(
            options
                .into_iter()
                .map(|(v, l)| (SharedString::from(v), SharedString::from(l)))
                .collect(),
            move |cx| SharedString::from(reader.read(cx).choice(which).provider.clone()),
            move |value, cx| {
                writer.update(cx, |m, cx| {
                    m.choose_provider(which, &value);
                    cx.notify();
                });
            },
        )
    };
    let model_field = match which {
        Brain::Fast => text(model, |f| &f.fast.model, |f, v| f.fast.model = v),
        Brain::Smart => text(model, |f| &f.smart.model, |f, v| f.smart.model = v),
    };
    let mut group = SettingGroup::new()
        .title(title)
        .item(SettingItem::new("Service", provider_field))
        .item(SettingItem::new("Model", model_field));
    match info {
        Some(info) if info.needs_key => {
            if info.has_page {
                let (backend, id) = (Rc::clone(backend), provider.clone());
                group = group.item(button_row(
                    "Where do I get a key?",
                    "Opens the service's page in your browser.",
                    match which {
                        Brain::Fast => "key-page-fast",
                        Brain::Smart => "key-page-smart",
                    },
                    "Open the page",
                    move |_| {
                        backend.request(
                            GuiKind::Settings,
                            Request::OpenProviderPage {
                                provider: id.clone(),
                            },
                        );
                    },
                ));
            }
            group = group.item(key_row(
                model,
                backend,
                provider,
                info.label,
                state.key_ready(&info.id),
            ));
        }
        _ => {}
    }
    group
}

fn computer_page(
    model: &Entity<SettingsModel>,
    backend: &Rc<dyn Requester>,
    cx: &App,
) -> SettingPage {
    let path = model
        .read(cx)
        .init()
        .map(|i| i.config_path.clone())
        .unwrap_or_default();
    let help = Rc::clone(backend);
    SettingPage::new("This computer").group(
        SettingGroup::new()
            .title("Files and setup")
            .description(format!(
                "The config file is at {path}. Your own notes in it are kept when you save here."
            ))
            .item(request_row(
                backend,
                "Config file",
                "Open it in a text editor.",
                "open-config",
                "Open config file",
                || Request::OpenConfig,
            ))
            .item(request_row(
                backend,
                "Read the config again",
                "After you changed it by hand.",
                "reload-config",
                "Reload",
                || Request::ReloadConfig,
            ))
            .item(request_row(
                backend,
                "Memory",
                "The folder where I keep what I remember.",
                "open-memory",
                "Open memory folder",
                || Request::OpenMemory,
            ))
            .item(setup_row(
                backend,
                "Setup",
                "Go through the first-run steps again.",
                "run-setup",
                "Run Setup again\u{2026}",
                "welcome",
            ))
            .item(button_row(
                "Help",
                "Read how Emily works in your browser.",
                "help",
                "Open help",
                move |_| {
                    help.request(GuiKind::Settings, Request::OpenLink { link: Link::Help });
                },
            )),
    )
}
