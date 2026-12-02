//! The pages of the Settings window: which rows each page has, and in which sections.
//!
//! A [`Page`] is a name, an icon and a function that builds its sections when the page is on
//! screen (only the open page is built). A [`Section`] is a small heading and a card of rows.
//! The rows themselves come from [`settings_rows`](super::settings_rows).

use std::rc::Rc;

use emily_core::config::SearchProvider;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::Button;
use gpui_kit::component::{ActiveTheme as _, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{App, Entity, ParentElement as _, SharedString, Styled as _, div};

use super::Requester;
use super::protocol::{GuiKind, Link, Request};
use emily_plugin::{Setting, SettingKind, Status as PluginStatus};

use super::settings::{PluginValue, SettingsForm};
use super::settings_choices::{language_options, languages_from_text, unload_options};
use super::settings_model::{Brain, SettingsModel};
use super::settings_rows::{
    Control, Row, button_row, choose, custom, dropdown, edit, enum_dropdown, key_row, request_row,
    setup_row, slider, switch, text, toggle,
};
use crate::usage_view::{Tally, compact};
use gpui_kit::component::Disableable as _;

/// A small heading over a card of rows.
pub(super) struct Section {
    /// The heading (none: the card stands alone).
    pub title: Option<SharedString>,
    /// A line of explanation under the heading.
    pub note: Option<SharedString>,
    /// The rows, top to bottom.
    pub items: Vec<Row>,
}

impl Section {
    fn new(title: &str, items: Vec<Row>) -> Self {
        Self {
            title: Some(title.to_owned().into()),
            note: None,
            items,
        }
    }

    fn note(mut self, note: impl Into<SharedString>) -> Self {
        self.note = Some(note.into());
        self
    }
}

/// Builds the sections of a page from the model, the backend and the app.
pub(super) type BuildSections =
    fn(&Entity<SettingsModel>, &Rc<dyn Requester>, &App) -> Vec<Section>;

/// A page of the sidebar.
pub(super) struct Page {
    /// Its name, in the sidebar and as the page title.
    pub title: &'static str,
    /// Its icon in the sidebar.
    pub icon: IconName,
    /// Builds the sections of the page.
    pub build: BuildSections,
    /// Opening the page asks for fresh usage numbers.
    pub loads_usage: bool,
}

/// Every page, in the order of the sidebar.
pub(super) const PAGES: [Page; 8] = [
    Page {
        title: "General",
        icon: IconName::User,
        build: general,
        loads_usage: false,
    },
    Page {
        title: "Listening",
        icon: IconName::Mic,
        build: listening,
        loads_usage: false,
    },
    Page {
        title: "Voice",
        icon: IconName::AudioLines,
        build: voice,
        loads_usage: false,
    },
    Page {
        title: "What I may do",
        icon: IconName::ShieldCheck,
        build: abilities,
        loads_usage: false,
    },
    Page {
        title: "My brain",
        icon: IconName::Brain,
        build: brain,
        loads_usage: false,
    },
    Page {
        title: "Plugins",
        icon: IconName::Puzzle,
        build: plugins,
        loads_usage: false,
    },
    Page {
        title: "Usage",
        icon: IconName::ChartPie,
        build: usage,
        loads_usage: true,
    },
    Page {
        title: "This computer",
        icon: IconName::Monitor,
        build: computer,
        loads_usage: false,
    },
];

fn wake_phrase(model: &Entity<SettingsModel>, cx: &App) -> String {
    model
        .read(cx)
        .init()
        .map(|i| i.wake_phrase.clone())
        .unwrap_or_default()
}

fn general(model: &Entity<SettingsModel>, backend: &Rc<dyn Requester>, cx: &App) -> Vec<Section> {
    let phrase = wake_phrase(model, cx);
    let (pick, open) = (Rc::clone(backend), Rc::clone(backend));
    let login = {
        let (reader, writer) = (model.clone(), model.clone());
        toggle(
            move |cx| reader.read(cx).login,
            move |value, cx| {
                writer.update(cx, |m, cx| {
                    m.login = value;
                    cx.notify();
                });
            },
        )
    };
    vec![
        Section::new(
            "You",
            vec![
                Row::new("My name", text(model, |f| &f.name, |f, v| f.name = v)).description(
                    format!("What I call myself. Wake phrase: \u{201C}{phrase}\u{201D}."),
                ),
                Row::new(
                    "Where you live",
                    text(model, |f| &f.home_location, |f, v| f.home_location = v),
                )
                .description("Used for the weather, for example London."),
            ],
        )
        .note("To change the wake phrase, use the config file."),
        Section::new(
            "Files",
            vec![
                Row::new(
                    "Workspace folder",
                    text(model, |f| &f.workspace, |f, v| f.workspace = v),
                )
                .description("The only folder where I may read and write your files."),
                button_row(
                    "Choose a folder",
                    "Pick the workspace folder in a dialog.",
                    "Choose\u{2026}",
                    move |_| pick.request(GuiKind::Settings, Request::PickFolder),
                ),
                button_row(
                    "Open the folder",
                    "Show it in the file manager.",
                    "Open",
                    move |_| open.request(GuiKind::Settings, Request::OpenWorkspace),
                ),
            ],
        ),
        Section::new(
            "Startup",
            vec![
                Row::new("Start Emily when I log in", login)
                    .description("Emily waits in the menu bar after you log in."),
            ],
        ),
    ]
}

fn listening(model: &Entity<SettingsModel>, backend: &Rc<dyn Requester>, cx: &App) -> Vec<Section> {
    let phrase = wake_phrase(model, cx);
    let languages = languages_text(&model.read(cx).form.languages);
    let listen = [
        ("wake", format!("Listen for \u{201C}{phrase}\u{201D}")),
        ("click", "Only when I click or use the shortcut".to_owned()),
        ("off", "Off".to_owned()),
    ];
    let listen: Vec<(&str, &str)> = listen.iter().map(|(a, b)| (*a, b.as_str())).collect();
    vec![
        Section::new(
            "Waking me up",
            vec![
                Row::new(
                    "How should I listen?",
                    enum_dropdown(model, &listen, |f| f.mode, |f, v| f.mode = v),
                ),
                Row::new(
                    "Wake word sensitivity",
                    slider(
                        model,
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
                request_row(
                    backend,
                    "Train the wake word",
                    format!("Teach me how you say \u{201C}{phrase}\u{201D}."),
                    "Train\u{2026}",
                    || Request::TrainWake,
                ),
            ],
        ),
        Section::new(
            "Languages",
            vec![
                Row::new(
                    "Languages I speak",
                    dropdown(
                        model,
                        language_options(&languages),
                        |f| languages_text(&f.languages),
                        |f, v| f.languages = v.to_owned(),
                    ),
                )
                .description("Helps me understand you. Fewer languages means fewer mistakes."),
            ],
        ),
        Section::new(
            "Shortcut",
            vec![
                Row::new("Shortcut", text(model, |f| &f.hotkey, |f, v| f.hotkey = v))
                    .description("For example Alt+Space or Ctrl+Shift+K."),
                Row::new(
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
                ),
                Row::new(
                    "Show the floating orb while I talk",
                    switch(model, |f| f.overlay, |f, v| f.overlay = v),
                ),
            ],
        ),
    ]
}

/// The voices the Japanese drop-down offers, as the config spells them. The last one is the
/// system's own Japanese voice: Kyoko on macOS; on Windows whichever Japanese voice is
/// installed (`system:ja`).
const JAPANESE_VOICES: [(&str, &str); 3] = [
    ("voicevox:No.7/アナウンス", "VOICEVOX No.7, announcer"),
    ("voicevox:No.7/ノーマル", "VOICEVOX No.7, normal"),
    SYSTEM_JAPANESE_VOICE,
];

#[cfg(target_os = "macos")]
const SYSTEM_JAPANESE_VOICE: (&str, &str) = ("system:Kyoko", "macOS Kyoko");
#[cfg(not(target_os = "macos"))]
const SYSTEM_JAPANESE_VOICE: (&str, &str) = ("system:ja", "Windows Japanese voice");

/// What the Japanese voice row says under it.
#[cfg(target_os = "macos")]
const JAPANESE_VOICE_NOTE: &str = "Used for Japanese sentences.";
/// What the Japanese voice row says under it. Windows has a Japanese voice only when the
/// Japanese speech pack is installed; without it the router reads Japanese with Kokoro.
#[cfg(not(target_os = "macos"))]
const JAPANESE_VOICE_NOTE: &str = "Used for Japanese sentences. The Windows Japanese voice \
needs the Japanese speech pack (Settings, Time & language, Speech); without it I read Japanese \
with my own Japanese voice.";

fn voice(model: &Entity<SettingsModel>, backend: &Rc<dyn Requester>, cx: &App) -> Vec<Section> {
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
    let current_speaker = state.form.output_device.clone();
    let mut speakers = vec![(String::new(), "Default speaker".to_owned())];
    speakers.extend(state.speakers.iter().map(|s| (s.clone(), s.clone())));
    if !current_speaker.is_empty() && !state.speakers.contains(&current_speaker) {
        speakers.push((current_speaker.clone(), current_speaker));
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
    let mut japanese: Vec<(String, String)> = JAPANESE_VOICES
        .iter()
        .map(|(id, label)| ((*id).to_owned(), (*label).to_owned()))
        .collect();
    let current_ja = state.form.ja_voice.clone();
    if !japanese.iter().any(|(id, _)| *id == current_ja) {
        japanese.push((current_ja.clone(), current_ja));
    }
    let mut japanese_items = vec![
        Row::new(
            "Japanese voice",
            dropdown(
                model,
                japanese,
                |f| f.ja_voice.clone(),
                |f, v| f.ja_voice = v.to_owned(),
            ),
        )
        .description(JAPANESE_VOICE_NOTE),
        Row::new(
            "Japanese speed",
            slider(
                model,
                (0.5, 1.5, 0.05),
                |f| f.japanese_speed,
                |f, v| f.japanese_speed = v,
                |v| format!("{v:.2}\u{d7}"),
            ),
        )
        .description("How fast I read Japanese. Slower is easier to follow."),
    ];
    if let Some(installed) = state.voicevox_installed() {
        let size = state
            .init()
            .and_then(|i| i.voicevox.as_ref())
            .map(|v| v.size.clone())
            .unwrap_or_default();
        japanese_items.push(voicevox_row(model, backend, installed, &size));
    }
    japanese_items.push(
        Row::new(
            "Kanji-only text is",
            dropdown(
                model,
                vec![
                    ("ja".to_owned(), "Japanese".to_owned()),
                    ("zh".to_owned(), "Chinese".to_owned()),
                ],
                |f| f.kanji_language.clone(),
                |f, v| f.kanji_language = v.to_owned(),
            ),
        )
        .description("Decides which voice reads words made only of kanji."),
    );
    vec![
        Section::new(
            "My voice",
            vec![
                Row::new("Voice", voice_field),
                Row::new(
                    "Speaking speed",
                    slider(
                        model,
                        (0.5, 2.0, 0.05),
                        |f| f.speed,
                        |f, v| f.speed = v,
                        |v| format!("{v:.2}\u{d7}"),
                    ),
                ),
            ],
        ),
        Section::new("Japanese", japanese_items),
        Section::new(
            "Hearing you",
            vec![
                Row::new(
                    "Microphone",
                    dropdown(
                        model,
                        mics,
                        |f| f.input_device.clone(),
                        |f, v| f.input_device = v.to_owned(),
                    ),
                ),
                Row::new(
                    "Speaker",
                    dropdown(
                        model,
                        speakers,
                        |f| f.output_device.clone(),
                        |f, v| f.output_device = v.to_owned(),
                    ),
                )
                .description("Where I speak. Choosing one turns off \"Talk over me\" unless it is a headset."),
                talk_over_row(model, cx),
                Row::new(
                    "Only listen to my voice",
                    switch(model, |f| f.only_my_voice, |f, v| f.only_my_voice = v),
                )
                .description(if has_voice {
                    "Your voice is saved."
                } else {
                    "Teach me your voice first, or this switch does nothing useful."
                }),
                setup_row(
                    backend,
                    "Teach me my voice",
                    "I learn how you sound from a few sentences.",
                    if has_voice {
                        "Teach again\u{2026}"
                    } else {
                        "Teach me\u{2026}"
                    },
                    "voice",
                ),
            ],
        ),
    ]
}

/// The row that shows whether the VOICEVOX voice files are here, and downloads them.
fn voicevox_row(
    model: &Entity<SettingsModel>,
    backend: &Rc<dyn Requester>,
    installed: bool,
    size: &str,
) -> Row {
    use super::events::ModelState;
    let (model, backend) = (model.clone(), Rc::clone(backend));
    Row::new(
        "VOICEVOX voice files",
        custom(move |_, _, cx| {
            let progress = model.read(cx).voicevox_download.clone();
            let (text, color, busy) = match (installed, progress) {
                (true, _) => ("Installed".to_owned(), cx.theme().success, false),
                (false, Some(ModelState::Downloading(pct))) => {
                    (format!("Downloading\u{2026} {pct}%"), cx.theme().muted_foreground, true)
                }
                (false, Some(ModelState::Failed(why))) => (why, cx.theme().danger, false),
                (false, _) => ("Not downloaded".to_owned(), cx.theme().warning, false),
            };
            let backend = Rc::clone(&backend);
            h_flex()
                .gap_3()
                .items_center()
                .child(div().text_sm().text_color(color).child(text))
                .when(!installed, |row| {
                    row.child(
                        Button::new("download-voicevox")
                            .label("Download")
                            .disabled(busy)
                            .on_click(move |_, _, _| {
                                backend.request(GuiKind::Settings, Request::DownloadVoicevox);
                            }),
                    )
                })
        }),
    )
    .description(format!(
        "The natural Japanese voices ({size}). Free for personal use; I say the credit \"VOICEVOX:<name>\" when one speaks."
    ))
}

fn abilities(model: &Entity<SettingsModel>, backend: &Rc<dyn Requester>, cx: &App) -> Vec<Section> {
    let search = model.read(cx).form.web_search;
    let tool =
        |title: &'static str, get: fn(&SettingsForm) -> bool, set: fn(&mut SettingsForm, bool)| {
            Row::new(title, switch(model, get, set))
        };
    let mut commands = vec![
        Row::new(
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
        ),
        Row::new(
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
        Row::new(
            "Do what I say without asking",
            switch(model, |f| f.trust, |f, v| f.trust = v),
        )
        .description("I still ask before sending messages or paying."),
    ];
    // The key row goes last: the rows before it keep their place when it comes and goes.
    let key_service = match search {
        SearchProvider::Tavily => Some(("tavily", "Tavily")),
        SearchProvider::Brave => Some(("brave", "Brave Search")),
        _ => None,
    };
    if let Some((id, label)) = key_service {
        let ready = model.read(cx).search_key_ready(id);
        commands.push(key_row(
            model,
            backend,
            id.to_owned(),
            label.to_owned(),
            ready,
        ));
    }
    vec![
        Section::new(
            "Tools",
            vec![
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
            ],
        )
        .note("Switch off anything you do not want me to use."),
        Section::new("Search and commands", commands),
    ]
}

fn brain(model: &Entity<SettingsModel>, backend: &Rc<dyn Requester>, cx: &App) -> Vec<Section> {
    vec![
        brain_section(model, backend, cx, Brain::Fast, "For talking")
            .note("A quick model for conversation."),
        brain_section(model, backend, cx, Brain::Smart, "For hard jobs")
            .note("A stronger model for hard jobs."),
    ]
}

fn brain_section(
    model: &Entity<SettingsModel>,
    backend: &Rc<dyn Requester>,
    cx: &App,
    which: Brain,
    title: &str,
) -> Section {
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
        choose(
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
    let mut items = vec![
        Row::new("Service", provider_field),
        Row::new("Model", model_field),
    ];
    if let Some(info) = info.filter(|i| i.needs_key) {
        if info.has_page {
            let (backend, id) = (Rc::clone(backend), provider.clone());
            items.push(button_row(
                "Where do I get a key?",
                "Opens the service's page in your browser.",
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
        items.push(key_row(
            model,
            backend,
            provider,
            info.label,
            state.key_ready(&info.id),
        ));
    }
    Section::new(title, items)
}

fn plugins(model: &Entity<SettingsModel>, _backend: &Rc<dyn Requester>, cx: &App) -> Vec<Section> {
    let state = model.read(cx);
    let plugins = state.init().map(|i| i.plugins.clone()).unwrap_or_default();
    if plugins.is_empty() {
        return vec![Section {
            title: None,
            note: Some("This build of Emily has no plugins.".into()),
            items: Vec::new(),
        }];
    }
    plugins
        .into_iter()
        .map(|plugin| {
            let manifest = plugin.manifest;
            let enabled = state
                .form
                .plugins
                .enabled
                .get(manifest.id)
                .copied()
                .unwrap_or(false);
            let mut items = vec![
                Row::new(
                    format!("{} is on", manifest.title),
                    plugin_switch(model, manifest.id),
                )
                .description(manifest.blurb),
            ];
            items.extend(
                manifest
                    .settings
                    .iter()
                    .map(|setting| setting_row(model, manifest.id, setting).disabled(!enabled)),
            );
            items.extend(
                plugin
                    .status
                    .iter()
                    .map(|status| status_row(status).disabled(!enabled)),
            );
            Section::new(manifest.title, items)
        })
        .collect()
}

/// The on/off switch of the plugin `id`.
fn plugin_switch(model: &Entity<SettingsModel>, id: &'static str) -> Control {
    let (reader, writer) = (model.clone(), model.clone());
    toggle(
        move |cx| {
            reader
                .read(cx)
                .form
                .plugins
                .enabled
                .get(id)
                .copied()
                .unwrap_or(false)
        },
        move |value, cx| {
            edit(&writer, cx, |form| {
                form.plugins.enabled.insert(id.to_owned(), value);
            });
        },
    )
}

/// One row for a plugin setting, as its kind says: a slider, a drop-down or a switch.
fn setting_row(model: &Entity<SettingsModel>, id: &'static str, setting: &'static Setting) -> Row {
    let key = setting.key;
    let value = move |form: &SettingsForm| form.plugins.values.get(id)?.get(key).cloned();
    let store = move |form: &mut SettingsForm, new: PluginValue| {
        if let Some(slot) = form
            .plugins
            .values
            .entry(id.to_owned())
            .or_default()
            .get_mut(key)
        {
            *slot = new;
        }
    };
    let control = match &setting.kind {
        SettingKind::Number {
            min,
            max,
            step,
            default,
            unit,
        } => {
            let (default, unit) = (*default, *unit);
            slider(
                model,
                (*min as f32, *max as f32, *step as f32),
                move |form| match value(form) {
                    Some(PluginValue::Number(n)) => n as f32,
                    _ => default as f32,
                },
                move |form, v| store(form, PluginValue::Number(v.round() as i64)),
                move |v| unit.show(v.round() as i64),
            )
        }
        SettingKind::Choice { options, default } => dropdown(
            model,
            options
                .iter()
                .map(|(word, label)| ((*word).to_owned(), (*label).to_owned()))
                .collect(),
            move |form| match value(form) {
                Some(PluginValue::Choice(word)) => word,
                _ => (*default).to_owned(),
            },
            move |form, word| store(form, PluginValue::Choice(word.to_owned())),
        ),
        SettingKind::Toggle { default } => {
            let (reader, writer, default) = (model.clone(), model.clone(), *default);
            toggle(
                move |cx| match value(&reader.read(cx).form) {
                    Some(PluginValue::Toggle(on)) => on,
                    _ => default,
                },
                move |on, cx| edit(&writer, cx, |form| store(form, PluginValue::Toggle(on))),
            )
        }
    };
    Row::new(setting.label, control).description(setting.description)
}

/// A read-only line about a plugin: a fact, not a setting.
fn status_row(status: &PluginStatus) -> Row {
    let (value, on) = (status.value.clone(), status.on);
    Row::new(
        status.label.clone(),
        custom(move |_, _, cx| {
            let color = if on {
                cx.theme().success
            } else {
                cx.theme().muted_foreground
            };
            div().text_sm().text_color(color).child(value.clone())
        }),
    )
    .description(status.description.clone())
}

/// "Talk over me": a switch, or (when the chosen devices rule it out) an off switch that cannot
/// be pressed, with the reason.
fn talk_over_row(model: &Entity<SettingsModel>, cx: &App) -> Row {
    use super::settings_choices::{TalkOver, talk_over};
    let state = model.read(cx);
    let verdict = state
        .audio_rule
        .as_ref()
        .map_or(TalkOver::Works, |(audio, default)| {
            talk_over(
                audio,
                &state.form.input_device,
                &state.form.output_device,
                default.as_deref(),
            )
        });
    let row = |control| Row::new("Talk over me", control);
    let live = || switch(model, |f| f.talk_over, |f, v| f.talk_over = v);
    match verdict {
        TalkOver::Works => row(live()).description("Interrupt me by talking, without saying stop."),
        TalkOver::Unsure => row(live()).description(
            "May be off: it needs the default microphone and speaker, or a headset for both.",
        ),
        TalkOver::Off => row(toggle(|_| false, |_, _| {}))
            .description(
                "Off for now: it needs the default microphone and speaker, or a headset. \
                 Choose those above to use it.",
            )
            .disabled(true),
    }
}

/// A list of languages in the form, in the one spelling the drop-down stores (so `" EN "` and
/// `"en"` are the same choice).
fn languages_text(raw: &str) -> String {
    languages_from_text(raw).join(",")
}

/// A read-only value on the right of a row.
fn value_text(text: String) -> Control {
    custom(move |_, _, cx| {
        div()
            .text_size(gpui_kit::px(14.))
            .text_color(cx.theme().muted_foreground)
            .child(text.clone())
    })
}

/// "12.3k tokens, 8 requests".
fn tally_text(t: &Tally) -> String {
    let asks = if t.requests == 1 {
        "request"
    } else {
        "requests"
    };
    format!("{} tokens, {} {asks}", compact(t.total()), t.requests)
}

/// The rows for one period: what was sent, what came back.
fn tally_rows(t: &Tally) -> Vec<Row> {
    vec![
        Row::new("In total", value_text(tally_text(t))),
        Row::new("Sent to the AI", value_text(compact(t.input))),
        Row::new("Written by the AI", value_text(compact(t.output))),
    ]
}

fn usage(model: &Entity<SettingsModel>, _: &Rc<dyn Requester>, cx: &App) -> Vec<Section> {
    let Some(usage) = model.read(cx).usage.clone() else {
        return vec![Section::new(
            "Reading the log\u{2026}",
            vec![Row::new("One moment", value_text(String::new()))],
        )];
    };
    let mut sections = vec![
        Section::new("Today", tally_rows(&usage.today)),
        Section::new("Last 7 days", tally_rows(&usage.week)),
    ];
    let by_model = if usage.models.is_empty() {
        vec![
            Row::new("Nothing yet", value_text(String::new()))
                .description("This fills in as I talk to the AI."),
        ]
    } else {
        usage
            .models
            .iter()
            .map(|(name, t)| Row::new(name.clone(), value_text(tally_text(t))))
            .collect()
    };
    sections.push(Section::new("By model, last 7 days", by_model));
    sections
}

fn computer(model: &Entity<SettingsModel>, backend: &Rc<dyn Requester>, cx: &App) -> Vec<Section> {
    let path = model
        .read(cx)
        .init()
        .map(|i| i.config_path.clone())
        .unwrap_or_default();
    let help = Rc::clone(backend);
    let keep = unload_options(model.read(cx).form.keep_models_secs);
    vec![
        Section::new(
            "Memory use",
            vec![
                Row::new(
                    "Keep models ready",
                    dropdown(
                        model,
                        keep,
                        |f| f.keep_models_secs.to_string(),
                        |f, v| {
                            if let Ok(secs) = v.parse() {
                                f.keep_models_secs = secs;
                            }
                        },
                    ),
                )
                .description(
                    "How long my speech models stay in memory when we are not talking. \
                     Shorter saves memory; longer answers the first words faster.",
                ),
            ],
        ),
        Section::new(
            "Files and setup",
            vec![
                request_row(
                    backend,
                    "Config file",
                    "Open it in a text editor.",
                    "Open config file",
                    || Request::OpenConfig,
                ),
                request_row(
                    backend,
                    "Read the config again",
                    "After you changed it by hand.",
                    "Reload",
                    || Request::ReloadConfig,
                ),
                request_row(
                    backend,
                    "Memory",
                    "The folder where I keep what I remember.",
                    "Open memory folder",
                    || Request::OpenMemory,
                ),
                setup_row(
                    backend,
                    "Setup",
                    "Go through the first-run steps again.",
                    "Run Setup again\u{2026}",
                    "welcome",
                ),
                button_row(
                    "Help",
                    "Read how Emily works in your browser.",
                    "Open help",
                    move |_| {
                        help.request(GuiKind::Settings, Request::OpenLink { link: Link::Help });
                    },
                ),
            ],
        )
        .note(format!(
            "The config file is at {path}. Your own notes in it are kept when you save here."
        )),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_page_has_a_name_and_the_sidebar_order_is_stable() {
        let names: Vec<&str> = PAGES.iter().map(|p| p.title).collect();
        assert_eq!(
            names,
            [
                "General",
                "Listening",
                "Voice",
                "What I may do",
                "My brain",
                "Plugins",
                "Usage",
                "This computer"
            ]
        );
    }

    #[test]
    fn the_japanese_voice_choices_are_valid_config_spellings() {
        for (id, label) in JAPANESE_VOICES {
            assert!(id.contains(':'), "{id}");
            assert!(!label.is_empty());
        }
        // macOS keeps Kyoko; Windows offers whichever Japanese voice is installed.
        let system = JAPANESE_VOICES[2].0;
        if cfg!(target_os = "macos") {
            assert_eq!(system, "system:Kyoko");
        } else {
            assert_eq!(system, "system:ja");
            assert!(JAPANESE_VOICE_NOTE.contains("speech pack"));
        }
    }
}
