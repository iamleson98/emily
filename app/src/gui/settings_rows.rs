//! The building blocks of the Settings pages: a [`Row`] (a title, a line of explanation and one
//! control) and the controls that go in it, bound to the form: switches, text boxes,
//! drop-downs, sliders, buttons and the API key box.
//!
//! [`settings_pages`](super::settings_pages) puts rows in order; the view draws them in cards.

use std::rc::Rc;

use gpui_kit::component::button::Button;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, AnyElement, App, AppContext as _, Entity, IntoElement, ParentElement as _,
    SharedString, Styled as _, Subscription, Window, div, px,
};

use super::Requester;
use super::protocol::{GuiKind, Request, Secret};
use super::settings::SettingsForm;
use super::settings_model::{SettingsModel, choice_id, parse_choice};

/// What a control is told when it is drawn.
pub(super) struct Slot {
    /// A name no other control on the page has (for the state a control keeps).
    pub key: SharedString,
    /// The row's title: the control's accessible name.
    pub title: SharedString,
    /// The row is switched off.
    pub disabled: bool,
}

/// Draws the control of a row.
pub(super) type Control = Rc<dyn Fn(&Slot, &mut Window, &mut App) -> AnyElement>;

/// A control drawn by `draw`.
pub(super) fn custom<E: IntoElement>(
    draw: impl Fn(&Slot, &mut Window, &mut App) -> E + 'static,
) -> Control {
    Rc::new(move |slot, window, cx| draw(slot, window, cx).into_any_element())
}

/// One row of a card.
pub(super) struct Row {
    title: SharedString,
    description: Option<SharedString>,
    control: Control,
    vertical: bool,
    disabled: bool,
}

impl Row {
    /// A row with a title and a control on the right.
    pub fn new(title: impl Into<SharedString>, control: Control) -> Self {
        Self {
            title: title.into(),
            description: None,
            control,
            vertical: false,
            disabled: false,
        }
    }

    /// A line of explanation under the title.
    pub fn description(mut self, text: impl Into<SharedString>) -> Self {
        self.description = Some(text.into());
        self
    }

    /// Put the control under the text, over the whole width (for wide controls).
    pub fn vertical(mut self) -> Self {
        self.vertical = true;
        self
    }

    /// Dim the row and switch its control off.
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Draw the row. `key` tells it apart from the others.
    pub fn render(self, key: String, window: &mut Window, cx: &mut App) -> AnyElement {
        let slot = Slot {
            key: key.into(),
            title: self.title.clone(),
            disabled: self.disabled,
        };
        let control = (self.control)(&slot, window, cx);
        let muted = cx.theme().muted_foreground;
        let text = v_flex()
            .gap_0p5()
            .flex_1()
            .min_w_0()
            .child(div().text_size(px(14.)).child(self.title))
            .when_some(self.description, |this, text| {
                this.child(div().text_size(px(12.)).text_color(muted).child(text))
            });
        let row = if self.vertical {
            v_flex()
                .gap_2()
                .child(text)
                .child(div().w_full().child(control))
        } else {
            v_flex().child(
                h_flex()
                    .gap_4()
                    .items_center()
                    .child(text)
                    .child(div().flex_none().child(control)),
            )
        };
        row.when(self.disabled, |row| row.opacity(0.5))
            .into_any_element()
    }
}

// ----- controls bound to values -----

/// A switch.
pub(super) fn toggle(
    get: impl Fn(&App) -> bool + 'static,
    set: impl Fn(bool, &mut App) + 'static,
) -> Control {
    let set = Rc::new(set);
    custom(move |slot, _, cx| {
        let set = Rc::clone(&set);
        Switch::new(slot.key.clone())
            .accessibility_label(slot.title.clone())
            .checked(get(cx))
            .disabled(slot.disabled)
            .on_click(move |checked: &bool, _, cx: &mut App| set(*checked, cx))
    })
}

/// What a text box keeps between two drawings.
struct InputKept {
    input: Entity<InputState>,
    _subscription: Subscription,
}

/// A text box. A change made elsewhere (a folder chosen in a dialog) shows in it too.
pub(super) fn input(
    get: impl Fn(&App) -> SharedString + 'static,
    set: impl Fn(SharedString, &mut App) + 'static,
) -> Control {
    let set = Rc::new(set);
    custom(move |slot, window, cx| {
        let value = get(cx);
        let kept = window.use_keyed_state(slot.key.clone(), cx, {
            let (value, set) = (value.clone(), Rc::clone(&set));
            move |window, cx| {
                let input = cx.new(|cx| InputState::new(window, cx).default_value(value));
                let subscription = cx.subscribe(&input, move |_, input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        set(input.read(cx).value(), cx);
                    }
                });
                InputKept {
                    input,
                    _subscription: subscription,
                }
            }
        });
        kept.update(cx, |kept, cx| {
            if kept.input.read(cx).value() != value {
                kept.input
                    .update(cx, |input, cx| input.set_value(value.clone(), window, cx));
            }
        });
        Input::new(&kept.read(cx).input)
            .aria_label(slot.title.clone())
            .disabled(slot.disabled)
            .w_64()
    })
}

/// A drop-down of (stored value, label) options.
pub(super) fn choose(
    options: Vec<(SharedString, SharedString)>,
    get: impl Fn(&App) -> SharedString + 'static,
    set: impl Fn(SharedString, &mut App) + 'static,
) -> Control {
    let set = Rc::new(set);
    custom(move |slot, _, cx| {
        let current = get(cx);
        let label = options
            .iter()
            .find(|(value, _)| *value == current)
            .map_or_else(|| current.clone(), |(_, label)| label.clone());
        let options = options.clone();
        let set = Rc::clone(&set);
        Button::new(slot.key.clone())
            .accessibility_label(format!("{}: {label}", slot.title))
            .label(label)
            .dropdown_caret(true)
            .outline()
            .disabled(slot.disabled)
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                options.iter().fold(menu, |menu, (value, label)| {
                    let (value, set) = (value.clone(), Rc::clone(&set));
                    menu.item(
                        PopupMenuItem::new(label.clone())
                            .checked(value == current)
                            .on_click(move |_, _, cx| set(value.clone(), cx)),
                    )
                })
            })
    })
}

// ----- controls bound to the form -----

/// Change the form and redraw.
pub(super) fn edit(
    model: &Entity<SettingsModel>,
    cx: &mut App,
    change: impl FnOnce(&mut SettingsForm),
) {
    model.update(cx, |m, cx| {
        change(&mut m.form);
        cx.notify();
    });
}

/// A switch bound to a yes/no value of the form.
pub(super) fn switch(
    model: &Entity<SettingsModel>,
    get: fn(&SettingsForm) -> bool,
    set: fn(&mut SettingsForm, bool),
) -> Control {
    let (reader, writer) = (model.clone(), model.clone());
    toggle(
        move |cx| get(&reader.read(cx).form),
        move |value, cx| edit(&writer, cx, |form| set(form, value)),
    )
}

/// A text box bound to a text value of the form.
pub(super) fn text(
    model: &Entity<SettingsModel>,
    get: fn(&SettingsForm) -> &str,
    set: fn(&mut SettingsForm, String),
) -> Control {
    let (reader, writer) = (model.clone(), model.clone());
    input(
        move |cx| SharedString::from(get(&reader.read(cx).form).to_owned()),
        move |value, cx| edit(&writer, cx, |form| set(form, value.to_string())),
    )
}

/// A drop-down bound to a value of the form. `options` are (stored value, label).
pub(super) fn dropdown(
    model: &Entity<SettingsModel>,
    options: Vec<(String, String)>,
    get: impl Fn(&SettingsForm) -> String + 'static,
    set: impl Fn(&mut SettingsForm, &str) + 'static,
) -> Control {
    let (reader, writer) = (model.clone(), model.clone());
    choose(
        options
            .into_iter()
            .map(|(value, label)| (SharedString::from(value), SharedString::from(label)))
            .collect(),
        move |cx| SharedString::from(get(&reader.read(cx).form)),
        move |value, cx| edit(&writer, cx, |form| set(form, &value)),
    )
}

/// A drop-down of the values an enum can have in the config.
pub(super) fn enum_dropdown<T>(
    model: &Entity<SettingsModel>,
    options: &[(&str, &str)],
    get: fn(&SettingsForm) -> T,
    set: fn(&mut SettingsForm, T),
) -> Control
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

/// What a slider keeps between two drawings.
struct SliderKept {
    state: Entity<SliderState>,
    _subscription: Subscription,
}

/// A slider with its value shown beside it. `range` is (smallest, largest, step).
pub(super) fn slider(
    model: &Entity<SettingsModel>,
    range: (f32, f32, f32),
    get: impl Fn(&SettingsForm) -> f32 + 'static,
    set: impl Fn(&mut SettingsForm, f32) + 'static,
    describe: impl Fn(f32) -> String + 'static,
) -> Control {
    let model = model.clone();
    let set = Rc::new(set);
    custom(move |slot, window, cx| {
        let current = get(&model.read(cx).form);
        let (set, writer) = (Rc::clone(&set), model.clone());
        let kept = window.use_keyed_state(slot.key.clone(), cx, move |_, cx| {
            let state = cx.new(|_| {
                SliderState::new()
                    .min(range.0)
                    .max(range.1)
                    .step(range.2)
                    .default_value(current)
            });
            let subscription = cx.subscribe(&state, move |_, _, event: &SliderEvent, cx| {
                if let SliderEvent::Change(value) = event {
                    let value = value.start();
                    edit(&writer, cx, |form| set(form, value));
                }
            });
            SliderKept {
                state,
                _subscription: subscription,
            }
        });
        h_flex()
            .w_64()
            .gap_3()
            .items_center()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Slider::new(&kept.read(cx).state).disabled(slot.disabled)),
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

// ----- buttons -----

/// A button.
pub(super) fn action(
    label: impl Into<SharedString> + Clone + 'static,
    run: impl Fn(&mut App) + Clone + 'static,
) -> Control {
    custom(move |slot, _, _| {
        let run = run.clone();
        Button::new(slot.key.clone())
            .label(label.clone())
            .disabled(slot.disabled)
            .on_click(move |_, _, cx| run(cx))
    })
}

/// A row that only has a button.
pub(super) fn button_row(
    title: &str,
    description: impl Into<SharedString>,
    label: impl Into<SharedString> + Clone + 'static,
    run: impl Fn(&mut App) + Clone + 'static,
) -> Row {
    Row::new(title.to_owned(), action(label, run)).description(description)
}

/// A button that sends one request.
pub(super) fn request_row(
    backend: &Rc<dyn Requester>,
    title: &str,
    description: impl Into<SharedString>,
    label: impl Into<SharedString> + Clone + 'static,
    request: fn() -> Request,
) -> Row {
    let backend = Rc::clone(backend);
    button_row(title, description, label, move |_| {
        backend.request(GuiKind::Settings, request());
    })
}

/// A button that opens the Setup window at a step.
pub(super) fn setup_row(
    backend: &Rc<dyn Requester>,
    title: &str,
    description: impl Into<SharedString>,
    label: impl Into<SharedString> + Clone + 'static,
    step: &'static str,
) -> Row {
    let backend = Rc::clone(backend);
    button_row(title, description, label, move |_| {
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
pub(super) fn key_row(
    model: &Entity<SettingsModel>,
    backend: &Rc<dyn Requester>,
    provider: String,
    label: String,
    ready: bool,
) -> Row {
    let (model, backend) = (model.clone(), Rc::clone(backend));
    let title = format!("{label} key");
    Row::new(
        title,
        custom(move |slot, window, cx| {
            let input = window.use_keyed_state(
                SharedString::from(format!("{}-key-{provider}", slot.key)),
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
            let button_label = if ready { "Replace key" } else { "Save key" };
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
            let (text, color) = match note {
                Some((_, outcome)) if outcome.ok => (outcome.message, cx.theme().success),
                Some((_, outcome)) => (outcome.message, cx.theme().danger),
                None if ready => ("Key saved".to_owned(), cx.theme().success),
                None => ("No key yet".to_owned(), cx.theme().warning),
            };
            v_flex()
                .w_full()
                .gap_2()
                .child(
                    h_flex()
                        .gap_2()
                        .child(div().flex_1().child(Input::new(&input).mask_toggle()))
                        .child(
                            Button::new(SharedString::from(format!("{}-save", slot.key)))
                                .label(button_label)
                                .on_click(move |_, window, cx| submit(window, cx)),
                        ),
                )
                .child(div().text_sm().text_color(color).child(text))
        }),
    )
    .description("Stored in the system key store, never in the config file.")
    .vertical()
}
