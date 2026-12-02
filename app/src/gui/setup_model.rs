//! What the Setup window knows and decides, without any drawing.
//!
//! [`SetupModel`] holds the steps, the step on screen and the state of each step (the key
//! check, the downloads, the microphone test, ...). The window reads it and calls its action
//! methods; each action returns the [`Request`]s to send. The answers from the background work
//! ([`GuiEvent`]) go through [`SetupModel::apply`]. Everything here is plain data and is tested
//! without a screen.
//!
//! The flow and the words follow the old web page: the steps come from the program
//! ([`SetupInit`]), a step may be skipped only if it says so, and each step starts clean when
//! the person arrives at it.

use std::collections::BTreeSet;

use super::events::{
    DeviceCode, EnrollEnd, GuiEvent, ModelState, Outcome, SetupInit, WakeResult as WakeOutcome,
};
use super::protocol::{Link, Request, Secret};
use super::settings_model::{StatusLine, Tone};
use super::status::{StepId, StepInfo};
use crate::cli::models::human_size;

/// What the microphone list calls "no choice made".
pub const DEFAULT_MIC: &str = "Default microphone";

fn line(text: impl Into<String>, tone: Tone) -> StatusLine {
    StatusLine {
        text: text.into(),
        tone,
    }
}

fn outcome_line(outcome: &Outcome, fallback: &str) -> StatusLine {
    let tone = if outcome.ok { Tone::Good } else { Tone::Bad };
    let text = if outcome.message.is_empty() && !outcome.ok {
        fallback
    } else {
        &outcome.message
    };
    line(text, tone)
}

/// What a pressed button should make the window do besides sending requests.
#[derive(Debug, PartialEq)]
pub struct Action {
    /// What to ask of the background work, in order.
    pub requests: Vec<Request>,
    /// Close the window afterwards.
    pub close: bool,
}

impl Action {
    fn none() -> Self {
        Self {
            requests: Vec::new(),
            close: false,
        }
    }

    fn requests(requests: Vec<Request>) -> Self {
        Self {
            requests,
            close: false,
        }
    }
}

/// How a step looks in the row of steps at the top.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PillState {
    /// The step on screen.
    Now,
    /// Finished.
    Done,
    /// Not yet.
    Todo,
}

/// One entry of the row of steps at the top.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pill {
    /// The step's title.
    pub title: &'static str,
    /// How it looks.
    pub state: PillState,
}

// ----- the key -----

/// The API key step.
#[derive(Debug, Clone, Default)]
pub struct KeyState {
    /// A key is being checked.
    pub checking: bool,
    /// The latest answer about the key.
    pub message: Option<StatusLine>,
}

// ----- the downloads -----

/// One model to download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelProgress {
    /// Catalog id.
    pub id: String,
    /// What it is for.
    pub label: String,
    /// Its size for people, such as "574 MB".
    pub size: String,
    /// Its size in bytes.
    pub size_bytes: u64,
    /// It is on this computer.
    pub installed: bool,
    /// Percent downloaded.
    pub pct: u8,
    /// It is downloading now.
    pub busy: bool,
    /// Why its download failed.
    pub error: Option<String>,
}

impl ModelProgress {
    /// The short word on the right of its row, and how it looks.
    pub fn state_label(&self) -> (String, Tone) {
        if self.installed {
            ("Ready".into(), Tone::Good)
        } else if self.error.is_some() {
            ("Failed".into(), Tone::Bad)
        } else if self.busy {
            (format!("{}%", self.pct), Tone::Muted)
        } else {
            ("Waiting".into(), Tone::Muted)
        }
    }

    /// The bar's fill, 0 to 100.
    pub fn fill(&self) -> f32 {
        if self.installed {
            100.0
        } else {
            f32::from(self.pct)
        }
    }
}

/// The downloads step.
#[derive(Debug, Clone, Default)]
pub struct Downloads {
    /// The models the settings use.
    pub rows: Vec<ModelProgress>,
    /// A download run is going.
    pub running: bool,
    /// The last run failed.
    pub failed: bool,
    /// The answer of the last run.
    pub message: Option<StatusLine>,
}

impl Downloads {
    /// Everything is on this computer.
    pub fn all_installed(&self) -> bool {
        self.rows.iter().all(|m| m.installed)
    }

    /// How much is still to download, in plain words.
    pub fn left_size(&self) -> String {
        human_size(
            self.rows
                .iter()
                .filter(|m| !m.installed)
                .map(|m| m.size_bytes)
                .sum(),
        )
    }

    /// Progress of the whole set, 0 to 100, by size.
    pub fn total_fill(&self) -> f32 {
        let weight = |m: &ModelProgress| m.size_bytes.max(1) as f64;
        let all: f64 = self.rows.iter().map(weight).sum();
        if all <= 0.0 {
            return 100.0;
        }
        let have: f64 = self
            .rows
            .iter()
            .map(|m| weight(m) * f64::from(m.fill()))
            .sum();
        (have / all) as f32
    }

    /// The text of the download button.
    pub fn button_label(&self) -> String {
        if self.all_installed() {
            "All downloaded".into()
        } else if self.failed {
            "Try again".into()
        } else {
            format!("Download {}", self.left_size())
        }
    }

    /// The download button may be pressed.
    pub fn button_enabled(&self) -> bool {
        !self.all_installed() && !self.running
    }

    /// The sentence above the list.
    pub fn lead(&self) -> &'static str {
        if self.all_installed() {
            "Everything I need is already on this computer."
        } else {
            "I need to download a few things once. After that I work without waiting."
        }
    }
}

// ----- the microphone -----

/// The microphone step.
#[derive(Debug, Clone, Default)]
pub struct MicState {
    /// The microphones found (without the default one).
    pub devices: Vec<String>,
    /// The one chosen ("" is the default).
    pub selected: String,
    /// The level meter is running.
    pub testing: bool,
    /// A test has ended at least once (the button then says "Test again").
    pub tried: bool,
    /// The latest answer.
    pub message: Option<StatusLine>,
}

impl MicState {
    /// The names for the list: the default first, then each microphone (and the chosen one,
    /// even if it is not plugged in now).
    pub fn choices(&self) -> Vec<String> {
        let mut names = vec![DEFAULT_MIC.to_owned()];
        names.extend(self.devices.iter().cloned());
        if !self.selected.is_empty() && !self.devices.contains(&self.selected) {
            names.push(self.selected.clone());
        }
        names
    }

    /// The chosen name as the list shows it.
    pub fn selected_name(&self) -> String {
        if self.selected.is_empty() {
            DEFAULT_MIC.to_owned()
        } else {
            self.selected.clone()
        }
    }
}

// ----- the wake word -----

/// Training the wake word.
#[derive(Debug, Clone)]
pub struct Training {
    /// It is running.
    pub active: bool,
    /// What to say, or what is going on.
    pub prompt: String,
    /// A line under it.
    pub note: Option<StatusLine>,
}

/// The wake-word step.
#[derive(Debug, Clone, Default)]
pub struct WakeState {
    /// Waiting to hear the phrase.
    pub listening: bool,
    /// A test has ended at least once (the button then says "Try again").
    pub tried: bool,
    /// The latest answer.
    pub message: Option<StatusLine>,
    /// Training, once it was asked for.
    pub training: Option<Training>,
}

impl WakeState {
    /// A test or training is running.
    pub fn busy(&self) -> bool {
        self.listening || self.training.as_ref().is_some_and(|t| t.active)
    }
}

// ----- the person's voice -----

/// Where voice enrollment is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VoicePhase {
    /// Not running.
    #[default]
    Idle,
    /// Started; downloading the speaker model or waiting for the first sentence.
    Preparing,
    /// A sentence is shown; waiting for "Record this sentence".
    Ready,
    /// The button was pressed; waiting for the recording to begin or the result to come.
    Working,
    /// Recording.
    Recording,
}

/// The sentence to read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sentence {
    /// The words to read.
    pub quote: String,
    /// Its place in the list, from 1.
    pub number: usize,
    /// How many sentences there are.
    pub total: usize,
    /// It is recorded again because it sounded different.
    pub again: bool,
}

/// Read the sentence and its place out of what the voice flow says, such as
/// `[2/6]  Read this aloud:  “Words.”` or `[again 3/6] ...`. `None` for any other message.
pub fn parse_sentence(text: &str) -> Option<Sentence> {
    let open = text.find('\u{201C}')?;
    let close = open + text[open..].find('\u{201D}')?;
    let quote = text[open + '\u{201C}'.len_utf8()..close].to_owned();
    if quote.is_empty() {
        return None;
    }
    let place = text.find('[').and_then(|start| {
        let inner = &text[start + 1..start + text[start..].find(']')?];
        let (inner, again) = inner
            .strip_prefix("again ")
            .map_or((inner, false), |rest| (rest, true));
        let (n, m) = inner.split_once('/')?;
        Some((n.trim().parse().ok()?, m.trim().parse().ok()?, again))
    })?;
    Some(Sentence {
        quote,
        number: place.0,
        total: place.1,
        again: place.2,
    })
}

/// The voice step.
#[derive(Debug, Clone, Default)]
pub struct VoiceState {
    /// A voice is saved.
    pub has_voice: bool,
    /// The saved voice was forgotten just now.
    pub forgotten: bool,
    /// A forget request is out.
    pub forgetting: bool,
    /// Where enrollment is.
    pub phase: VoicePhase,
    /// The sentence to read.
    pub sentence: Option<Sentence>,
    /// How far enrollment has come, 0 to 100.
    pub progress: f32,
    /// A line under the panel.
    pub message: Option<StatusLine>,
}

impl VoiceState {
    /// Enrollment is running (nothing else may be done meanwhile).
    pub fn busy(&self) -> bool {
        self.phase != VoicePhase::Idle
    }

    /// The panel with the sentence and the meter is shown.
    pub fn panel_visible(&self) -> bool {
        self.busy()
    }

    /// The "Record this sentence" button is shown.
    pub fn record_visible(&self) -> bool {
        !matches!(self.phase, VoicePhase::Idle | VoicePhase::Preparing)
    }

    /// The "Record this sentence" button may be pressed.
    pub fn record_enabled(&self) -> bool {
        self.phase == VoicePhase::Ready
    }
}

// ----- Microsoft -----

/// The Microsoft sign-in step (Windows only; the steps list has it only there).
#[derive(Debug, Clone, Default)]
pub struct MicrosoftState {
    /// Waiting for the code or for the sign-in to end.
    pub signing_in: bool,
    /// The code to type on Microsoft's page.
    pub code: Option<DeviceCode>,
    /// The latest answer.
    pub message: Option<StatusLine>,
    /// An account is signed in.
    pub signed_in: bool,
}

// ----- the model -----

/// The state of the Setup window.
#[derive(Debug, Clone, Default)]
pub struct SetupModel {
    /// What the program told us when the window opened (`None` until then).
    init: Option<SetupInit>,
    /// The step on screen.
    index: usize,
    /// Steps finished in this window.
    finished: BTreeSet<StepId>,
    /// The window cannot work; this says why.
    pub fatal: Option<String>,
    /// A line in the bottom bar (it goes away with the next step).
    pub note: Option<StatusLine>,
    /// The key is still missing.
    needs_key: bool,
    /// The key step.
    pub key: KeyState,
    /// The downloads step.
    pub downloads: Downloads,
    /// The microphone step.
    pub mic: MicState,
    /// The wake-word step.
    pub wake: WakeState,
    /// The voice step.
    pub voice: VoiceState,
    /// The Microsoft step.
    pub microsoft: MicrosoftState,
    /// Start at login, as chosen on the login step.
    pub login: bool,
    /// The microphone level, 0 to 1.
    pub level: f32,
}

impl SetupModel {
    /// A model that waits for [`GuiEvent::SetupInit`].
    pub fn new() -> Self {
        Self {
            login: true,
            ..Self::default()
        }
    }

    /// The facts from the program, once they have arrived.
    pub fn init(&self) -> Option<&SetupInit> {
        self.init.as_ref()
    }

    /// This is Windows (the facts say so).
    fn windows(&self) -> bool {
        self.init.as_ref().is_some_and(|i| i.windows)
    }

    /// Where Emily's icon lives, in the words of the system.
    pub fn icon_place(&self) -> &'static str {
        if self.windows() {
            "system tray"
        } else {
            "menu bar"
        }
    }

    /// The words of the microphone step. macOS asks the person the first time; Windows never
    /// asks about desktop apps, so the switch must be on in Settings.
    pub fn mic_intro(&self) -> &'static str {
        if self.windows() {
            "Let me check that I can hear you. If I hear nothing, open the microphone settings \
             and turn on \u{201C}Let desktop apps access your microphone\u{201D}."
        } else {
            "Let me check that I can hear you. Your computer may ask if I can use the \
             microphone. Please say yes."
        }
    }

    /// The microphone step's button to the system's microphone settings (Windows only).
    pub fn mic_settings_link(&self) -> Option<Link> {
        self.windows().then_some(Link::MicrophoneSettings)
    }

    /// The steps, in order.
    pub fn steps(&self) -> &[StepInfo] {
        self.init.as_ref().map_or(&[], |i| i.steps.as_slice())
    }

    /// The position of the step on screen.
    #[cfg(test)]
    pub fn index(&self) -> usize {
        self.index
    }

    /// The step on screen.
    pub fn step(&self) -> Option<StepId> {
        self.steps().get(self.index).map(|s| s.id)
    }

    /// This step is finished (checked on the computer, or finished here). The first and last
    /// pages are never "finished".
    pub fn is_done(&self, id: StepId) -> bool {
        if matches!(id, StepId::Welcome | StepId::Done) {
            return false;
        }
        self.finished.contains(&id) || self.steps().iter().any(|s| s.id == id && s.done)
    }

    /// The row of steps at the top (without the first and last pages).
    pub fn pills(&self) -> Vec<Pill> {
        self.steps()
            .iter()
            .enumerate()
            .filter(|(_, s)| !matches!(s.id, StepId::Welcome | StepId::Done))
            .map(|(i, s)| Pill {
                title: s.title,
                state: if i == self.index {
                    PillState::Now
                } else if self.is_done(s.id) {
                    PillState::Done
                } else {
                    PillState::Todo
                },
            })
            .collect()
    }

    /// The key is still missing.
    pub fn needs_key(&self) -> bool {
        self.needs_key
    }

    /// Something is running that must end before the person moves on.
    pub fn busy(&self) -> bool {
        self.voice.busy()
    }

    // ----- the bottom bar -----

    /// The Back button is shown.
    pub fn back_visible(&self) -> bool {
        self.index > 0
    }

    /// "Not now" is shown (on the first page only).
    pub fn not_now_visible(&self) -> bool {
        self.step() == Some(StepId::Welcome)
    }

    /// The text of the main button.
    pub fn next_label(&self) -> &'static str {
        match self.step() {
            Some(StepId::Done) => "Finish",
            Some(StepId::Welcome) => "Let\u{2019}s start",
            Some(StepId::Key | StepId::Models | StepId::Login) | None => "Next",
            Some(id) if self.is_done(id) => "Next",
            Some(_) => "Skip",
        }
    }

    /// The main button may be pressed. The key and the downloads cannot be passed before they
    /// are done; the other steps can be skipped.
    pub fn next_enabled(&self) -> bool {
        if self.init.is_none() || self.busy() {
            return false;
        }
        match self.step() {
            Some(StepId::Key) => !self.needs_key,
            Some(StepId::Models) => self.downloads.all_installed(),
            Some(_) => true,
            None => false,
        }
    }

    /// The main button was pressed.
    pub fn next(&mut self) -> Action {
        let Some(id) = self.step().filter(|_| self.next_enabled()) else {
            return Action::none();
        };
        let mut requests = Vec::new();
        match id {
            StepId::Welcome => requests.push(Request::Started),
            StepId::Login => {
                requests.push(Request::SetLogin { on: self.login });
                requests.push(self.finish_step(id));
            }
            StepId::Done => {
                requests.extend([Request::Finish, Request::Close]);
                return Action {
                    requests,
                    close: true,
                };
            }
            _ => {
                let skippable = self.steps().get(self.index).is_some_and(|s| s.skippable);
                if skippable && !self.is_done(id) {
                    requests.push(Request::StepSkipped {
                        step: id.as_str().to_owned(),
                    });
                }
            }
        }
        requests.extend(self.go(self.index + 1));
        Action::requests(requests)
    }

    /// The Back button was pressed.
    pub fn back(&mut self) -> Action {
        if self.index == 0 {
            return Action::none();
        }
        Action::requests(self.go(self.index - 1))
    }

    /// "Not now" was pressed: do not open Setup by itself again, and close.
    pub fn not_now(&mut self) -> Action {
        Action {
            requests: vec![Request::Dismiss],
            close: true,
        }
    }

    /// Show step `index` (kept inside the list): the new step starts clean and whatever the
    /// old one was recording stops.
    fn go(&mut self, index: usize) -> Vec<Request> {
        let last = self.steps().len().saturating_sub(1);
        self.index = index.min(last);
        let mut requests = vec![Request::AudioStop];
        requests.extend(self.enter());
        requests
    }

    /// Reset what belongs to the step on screen.
    fn enter(&mut self) -> Vec<Request> {
        self.note = None;
        self.level = 0.0;
        self.key = KeyState::default();
        self.mic.testing = false;
        self.mic.tried = false;
        self.mic.message = None;
        self.wake = WakeState::default();
        self.voice = VoiceState {
            has_voice: self.voice.has_voice,
            ..VoiceState::default()
        };
        self.microsoft.signing_in = false;
        self.microsoft.code = None;
        self.microsoft.message = None;
        if self.step() == Some(StepId::Microphone) {
            vec![Request::ListMics]
        } else {
            Vec::new()
        }
    }

    fn finish_step(&mut self, id: StepId) -> Request {
        self.finished.insert(id);
        Request::StepDone {
            step: id.as_str().to_owned(),
        }
    }

    // ----- the key -----

    /// "Save key" was pressed with this text in the box. The text is trimmed; nothing is sent
    /// for an empty box.
    pub fn submit_key(&mut self, typed: &str) -> Option<Request> {
        let key = typed.trim();
        if self.key.checking {
            return None;
        }
        if key.is_empty() {
            self.key.message = Some(line("Paste your key first.", Tone::Bad));
            return None;
        }
        let provider = self.init.as_ref()?.status.provider.clone();
        self.key.checking = true;
        self.key.message = Some(line("Checking your key\u{2026}", Tone::Muted));
        Some(Request::SaveKey {
            provider,
            key: Secret::new(key.to_owned()),
        })
    }

    /// "Get a key": open the page where the service gives them out.
    pub fn key_page(&self) -> Option<Request> {
        let init = self.init.as_ref().filter(|i| i.has_key_page)?;
        Some(if init.status.provider == "deepseek" {
            Request::OpenLink {
                link: Link::DeepseekKeys,
            }
        } else {
            Request::OpenProviderPage {
                provider: init.status.provider.clone(),
            }
        })
    }

    // ----- the downloads -----

    /// The download button was pressed.
    pub fn download(&mut self) -> Option<Request> {
        if !self.downloads.button_enabled() {
            return None;
        }
        self.downloads.failed = false;
        self.downloads.running = true;
        self.downloads.message = None;
        for row in &mut self.downloads.rows {
            row.error = None;
        }
        Some(Request::DownloadModels)
    }

    // ----- the microphone -----

    /// Another microphone was chosen in the list (`""` is the default).
    pub fn choose_mic(&mut self, device: &str) {
        self.mic.selected = if device == DEFAULT_MIC {
            String::new()
        } else {
            device.to_owned()
        };
    }

    /// "Test microphone" was pressed.
    pub fn test_mic(&mut self) -> Vec<Request> {
        if self.mic.testing {
            return Vec::new();
        }
        self.mic.testing = true;
        self.mic.message = Some(line("Say something\u{2026}", Tone::Muted));
        let device = self.mic.selected.clone();
        vec![
            Request::SetInputDevice {
                device: device.clone(),
            },
            Request::MicStart { device },
        ]
    }

    // ----- the wake word -----

    /// The wake phrase, for display.
    pub fn wake_phrase(&self) -> &str {
        self.init.as_ref().map_or("", |i| i.wake_phrase.as_str())
    }

    /// "Try it now" was pressed.
    pub fn wake_test(&mut self) -> Option<Request> {
        if self.wake.busy() {
            return None;
        }
        self.wake.listening = true;
        self.wake.message = Some(line(
            format!("Say \u{201C}{}\u{201D}\u{2026}", self.wake_phrase()),
            Tone::Muted,
        ));
        Some(Request::WakeTest)
    }

    /// "Train for my voice" was pressed.
    pub fn wake_train(&mut self) -> Option<Request> {
        if self.wake.busy() {
            return None;
        }
        self.wake.training = Some(Training {
            active: true,
            prompt: "Getting ready\u{2026}".into(),
            note: None,
        });
        Some(Request::WakeTrain)
    }

    // ----- the person's voice -----

    /// The voice step's opening line, and how it looks.
    pub fn voice_intro(&self) -> (String, Tone) {
        let total = self.init.as_ref().map_or(0, |i| i.sentences);
        if self.voice.has_voice {
            (
                "Your voice is saved. I ignore voices that are not yours.".into(),
                Tone::Good,
            )
        } else if self.voice.forgotten {
            (
                "Your voice is forgotten. I listen to everyone again.".into(),
                Tone::Muted,
            )
        } else {
            (
                format!(
                    "Optional. If you read {total} short sentences, I learn your voice and \
                     ignore other people and the TV. If you skip this, I listen to everyone."
                ),
                Tone::Muted,
            )
        }
    }

    /// "Start" (or "Teach me again") was pressed.
    pub fn enroll_start(&mut self) -> Option<Request> {
        if self.voice.busy() || self.voice.forgetting {
            return None;
        }
        self.voice.phase = VoicePhase::Preparing;
        self.voice.sentence = None;
        self.voice.progress = 0.0;
        self.voice.message = Some(line("Getting ready\u{2026}", Tone::Muted));
        Some(Request::EnrollStart)
    }

    /// "Record this sentence" was pressed.
    pub fn enroll_go(&mut self) -> Option<Request> {
        if !self.voice.record_enabled() {
            return None;
        }
        self.voice.phase = VoicePhase::Working;
        Some(Request::EnrollGo)
    }

    /// "Stop" was pressed while enrolling.
    pub fn enroll_stop(&mut self) -> Option<Request> {
        self.voice.busy().then_some(Request::AudioStop)
    }

    /// "Forget my voice" was pressed.
    pub fn forget_voice(&mut self) -> Option<Request> {
        if !self.voice.has_voice || self.voice.busy() || self.voice.forgetting {
            return None;
        }
        self.voice.forgetting = true;
        Some(Request::VoiceForget)
    }

    // ----- Microsoft -----

    /// "Sign in" was pressed with this application id in the box.
    pub fn sign_in(&mut self, client_id: &str) -> Option<Request> {
        if self.microsoft.signing_in {
            return None;
        }
        let id = client_id.trim();
        if id.is_empty() {
            self.microsoft.message =
                Some(line("Type the Application (client) ID first.", Tone::Bad));
            return None;
        }
        self.microsoft.message = Some(line("Asking Microsoft for a code\u{2026}", Tone::Muted));
        self.microsoft.signing_in = true;
        Some(Request::MicrosoftSignIn {
            client_id: id.to_owned(),
        })
    }

    // ----- the answers from the background work -----

    /// Follow one event from the background work. Returns what to ask next, if anything.
    pub fn apply(&mut self, event: GuiEvent) -> Vec<Request> {
        match event {
            GuiEvent::SetupInit(init) => return self.start(*init),
            GuiEvent::Fatal(text) => self.fatal = Some(text),
            GuiEvent::Notice(text) => self.note = Some(line(text, Tone::Warn)),
            GuiEvent::Goto(step) => {
                if let Some(at) = self.steps().iter().position(|s| s.id.as_str() == step) {
                    return self.go(at);
                }
            }
            GuiEvent::KeyResult { provider, outcome } => self.key_result(&provider, &outcome),
            GuiEvent::Model { id, state } => self.model_event(&id, state),
            GuiEvent::ModelsDone(outcome) => self.models_done(&outcome),
            GuiEvent::Mics(devices) => self.mic.devices = devices,
            GuiEvent::Level(level) => self.level = level.clamp(0.0, 1.0),
            GuiEvent::MicResult { outcome, .. } => return self.mic_result(&outcome),
            GuiEvent::WakeResult(result) => return self.wake_result(result),
            GuiEvent::TrainSay(_)
            | GuiEvent::TrainRecording
            | GuiEvent::TrainLearning
            | GuiEvent::TrainDone(_) => return self.training_event(event),
            GuiEvent::EnrollModel(_)
            | GuiEvent::EnrollSay(_)
            | GuiEvent::EnrollReady
            | GuiEvent::EnrollRecording
            | GuiEvent::EnrollCaptured
            | GuiEvent::EnrollDone(_) => return self.enroll_event(event),
            GuiEvent::VoiceForgotten(outcome) => self.voice_forgotten(&outcome),
            GuiEvent::MicrosoftCode(code) => {
                if self.microsoft.signing_in {
                    self.microsoft.code = Some(code);
                    self.microsoft.message = None;
                }
            }
            GuiEvent::MicrosoftResult(outcome) => return self.microsoft_result(&outcome),
            GuiEvent::LoginResult { outcome, .. } => {
                if !outcome.ok {
                    self.note = Some(line(
                        format!("Could not change it: {}", outcome.message),
                        Tone::Bad,
                    ));
                }
            }
            // The rest belongs to the Settings window.
            GuiEvent::SettingsInit(_)
            | GuiEvent::Saved { .. }
            | GuiEvent::Folder(_)
            | GuiEvent::Speakers(_)
            | GuiEvent::AudioRule { .. }
            | GuiEvent::Usage(_) => {}
        }
        Vec::new()
    }

    fn start(&mut self, init: SetupInit) -> Vec<Request> {
        self.needs_key = init.status.needs_key;
        self.downloads = Downloads {
            rows: init
                .status
                .models
                .iter()
                .map(|m| ModelProgress {
                    id: m.id.clone(),
                    label: m.label.clone(),
                    size: m.size.clone(),
                    size_bytes: m.size_bytes,
                    installed: m.installed,
                    pct: if m.installed { 100 } else { 0 },
                    busy: false,
                    error: None,
                })
                .collect(),
            ..Downloads::default()
        };
        self.mic.selected = init.input_device.clone();
        self.voice.has_voice = init.has_voice;
        self.microsoft.signed_in = init.signed_in;
        self.index = init.start.min(init.steps.len().saturating_sub(1));
        self.init = Some(init);
        self.enter()
    }

    fn key_result(&mut self, provider: &str, outcome: &Outcome) {
        let ours = self
            .init
            .as_ref()
            .is_some_and(|i| i.status.provider == provider);
        if !ours {
            return;
        }
        self.key.checking = false;
        self.key.message = Some(outcome_line(outcome, "That key did not work."));
        if outcome.ok {
            self.needs_key = false;
            self.finished.insert(StepId::Key);
        }
    }

    fn model_event(&mut self, id: &str, state: ModelState) {
        let Some(row) = self.downloads.rows.iter_mut().find(|m| m.id == id) else {
            return;
        };
        match state {
            ModelState::Downloading(pct) => {
                row.busy = true;
                row.pct = pct.min(100);
            }
            ModelState::Done => {
                row.installed = true;
                row.busy = false;
                row.pct = 100;
            }
            ModelState::Failed(why) => {
                row.error = Some(why);
                row.busy = false;
            }
        }
        if self.downloads.all_installed() {
            self.finished.insert(StepId::Models);
        }
    }

    fn models_done(&mut self, outcome: &Outcome) {
        self.downloads.running = false;
        self.downloads.failed = !outcome.ok;
        let text = if outcome.ok {
            "Everything is downloaded."
        } else if outcome.message.is_empty() {
            "The download failed. Check your internet connection and try again."
        } else {
            &outcome.message
        };
        self.downloads.message = Some(line(text, if outcome.ok { Tone::Good } else { Tone::Bad }));
    }

    fn mic_result(&mut self, outcome: &Outcome) -> Vec<Request> {
        if !self.mic.testing {
            return Vec::new();
        }
        self.mic.testing = false;
        self.mic.tried = true;
        self.level = 0.0;
        self.mic.message = Some(outcome_line(outcome, "That did not work."));
        if outcome.ok {
            vec![self.finish_step(StepId::Microphone)]
        } else {
            Vec::new()
        }
    }

    fn wake_result(&mut self, result: WakeOutcome) -> Vec<Request> {
        if !self.wake.listening {
            return Vec::new();
        }
        self.wake.listening = false;
        self.wake.tried = true;
        self.level = 0.0;
        let (text, tone) = match result {
            WakeOutcome::Heard => ("I heard you. That works.".to_owned(), Tone::Good),
            WakeOutcome::Timeout => (
                "I did not hear it. Try again a bit louder, or use \u{201C}Train for my voice\u{201D}."
                    .to_owned(),
                Tone::Warn,
            ),
            WakeOutcome::NoModel => (
                "The wake word download is missing. Go back one step to the downloads.".to_owned(),
                Tone::Bad,
            ),
            WakeOutcome::Error(message) if message.is_empty() => {
                ("That did not work.".to_owned(), Tone::Bad)
            }
            WakeOutcome::Error(message) => (message, Tone::Bad),
        };
        let heard = tone == Tone::Good;
        self.wake.message = Some(line(text, tone));
        if heard {
            vec![self.finish_step(StepId::Wake)]
        } else {
            Vec::new()
        }
    }

    fn training_event(&mut self, event: GuiEvent) -> Vec<Request> {
        let Some(training) = self.wake.training.as_mut().filter(|t| t.active) else {
            return Vec::new();
        };
        match event {
            GuiEvent::TrainSay(text) => {
                training.prompt = text;
                training.note = None;
            }
            GuiEvent::TrainRecording => {
                training.note = Some(line("Recording\u{2026} say it now.", Tone::Warn));
            }
            GuiEvent::TrainLearning => {
                training.prompt = "Learning your voice\u{2026}".into();
                training.note = None;
            }
            GuiEvent::TrainDone(outcome) => {
                training.active = false;
                training.prompt = if outcome.ok {
                    "Done.".into()
                } else {
                    "That did not work.".into()
                };
                training.note = Some(line(
                    outcome.message.clone(),
                    if outcome.ok { Tone::Good } else { Tone::Bad },
                ));
                self.level = 0.0;
                if outcome.ok {
                    return vec![self.finish_step(StepId::Wake)];
                }
            }
            _ => {}
        }
        Vec::new()
    }

    fn enroll_event(&mut self, event: GuiEvent) -> Vec<Request> {
        if !self.voice.busy() {
            // Late news of something that was stopped.
            return Vec::new();
        }
        match event {
            GuiEvent::EnrollModel(pct) => {
                let text = if pct >= 100 {
                    "Ready.".to_owned()
                } else {
                    format!("Downloading the voice model\u{2026} {pct}%")
                };
                self.voice.message = Some(line(text, Tone::Muted));
            }
            GuiEvent::EnrollSay(text) => {
                if let Some(sentence) = parse_sentence(&text) {
                    self.voice.progress = (sentence.number.saturating_sub(1) as f32
                        / sentence.total.max(1) as f32)
                        * 100.0;
                    self.voice.sentence = Some(sentence);
                    self.voice.message = None;
                } else {
                    self.voice.message = Some(line(text, Tone::Warn));
                }
            }
            GuiEvent::EnrollReady => {
                self.voice.phase = VoicePhase::Ready;
                if self.voice.message.is_none() {
                    self.voice.message = Some(line(
                        "Press the button, then read the sentence out loud.",
                        Tone::Muted,
                    ));
                }
            }
            GuiEvent::EnrollRecording => {
                self.voice.phase = VoicePhase::Recording;
                self.voice.message = Some(line(
                    "Recording\u{2026} read the sentence. I stop when you stop talking.",
                    Tone::Warn,
                ));
            }
            GuiEvent::EnrollCaptured => {
                self.voice.phase = VoicePhase::Working;
                self.level = 0.0;
                self.voice.message = None;
            }
            GuiEvent::EnrollDone(end) => return self.enroll_done(end),
            _ => {}
        }
        Vec::new()
    }

    fn enroll_done(&mut self, end: EnrollEnd) -> Vec<Request> {
        self.voice.phase = VoicePhase::Idle;
        self.level = 0.0;
        match end {
            EnrollEnd::Done(message) => {
                self.voice.progress = 100.0;
                self.voice.sentence = None;
                self.voice.has_voice = true;
                self.voice.forgotten = false;
                self.voice.message = Some(line(message, Tone::Good));
                return vec![self.finish_step(StepId::Voice)];
            }
            EnrollEnd::Cancelled => {
                self.voice.message = Some(line("Stopped. Nothing was saved.", Tone::Muted));
            }
            EnrollEnd::Failed(message) => {
                let text = if message.is_empty() {
                    "That did not work.".to_owned()
                } else {
                    message
                };
                self.voice.message = Some(line(text, Tone::Bad));
            }
        }
        Vec::new()
    }

    fn voice_forgotten(&mut self, outcome: &Outcome) {
        self.voice.forgetting = false;
        if outcome.ok {
            self.voice.has_voice = false;
            self.voice.forgotten = true;
            self.voice.message = None;
        } else {
            self.voice.message = Some(line(outcome.message.clone(), Tone::Bad));
        }
    }

    fn microsoft_result(&mut self, outcome: &Outcome) -> Vec<Request> {
        if !self.microsoft.signing_in {
            return Vec::new();
        }
        self.microsoft.signing_in = false;
        self.microsoft.code = None;
        if outcome.ok {
            self.microsoft.message = Some(line(
                format!("Signed in as {}.", outcome.message),
                Tone::Good,
            ));
            self.microsoft.signed_in = true;
            return vec![self.finish_step(StepId::Microsoft)];
        }
        self.microsoft.message = Some(outcome_line(outcome, "That did not work."));
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::status::{ModelRow, Status};

    fn step(id: StepId, done: bool) -> StepInfo {
        StepInfo {
            id,
            title: match id {
                StepId::Welcome => "Welcome",
                StepId::Key => "Your key",
                StepId::Models => "Downloads",
                StepId::Microphone => "Microphone",
                StepId::Wake => "Hey Emily",
                StepId::Voice => "Your voice",
                StepId::Microsoft => "Microsoft",
                StepId::Login => "Start at login",
                StepId::Done => "Done",
            },
            skippable: !matches!(
                id,
                StepId::Welcome | StepId::Key | StepId::Models | StepId::Done
            ),
            done,
            skipped: false,
        }
    }

    fn model(id: &str, mb: u64, installed: bool) -> ModelRow {
        ModelRow {
            id: id.into(),
            label: format!("Model {id}"),
            size_bytes: mb * 1_000_000,
            size: format!("{mb} MB"),
            installed,
        }
    }

    fn init() -> SetupInit {
        let steps = [
            StepId::Welcome,
            StepId::Key,
            StepId::Models,
            StepId::Microphone,
            StepId::Wake,
            StepId::Voice,
            StepId::Login,
            StepId::Done,
        ]
        .into_iter()
        .map(|id| step(id, false))
        .collect();
        SetupInit {
            name: "Emily".into(),
            wake_phrase: "Hey Emily".into(),
            windows: false,
            status: Status {
                provider: "deepseek".into(),
                needs_key: true,
                models: vec![model("a", 300, false), model("b", 100, false)],
            },
            provider_name: "DeepSeek".into(),
            has_key_page: true,
            missing_size: "400 MB".into(),
            steps,
            start: 0,
            has_voice: false,
            login_on: false,
            signed_in: false,
            client_id: String::new(),
            input_device: String::new(),
            sentences: 6,
            keystore: "the Keychain".into(),
            hotkey: "Option+Space".into(),
        }
    }

    fn loaded() -> SetupModel {
        let mut m = SetupModel::new();
        m.apply(GuiEvent::SetupInit(Box::new(init())));
        m
    }

    /// A model standing on `id`, with the key and the downloads done.
    fn at(id: StepId) -> SetupModel {
        let mut m = loaded();
        m.needs_key = false;
        for row in &mut m.downloads.rows {
            row.installed = true;
        }
        let at = m.steps().iter().position(|s| s.id == id).expect("step");
        m.apply(GuiEvent::Goto(id.as_str().into()));
        assert_eq!(m.index(), at);
        m
    }

    #[test]
    fn nothing_happens_before_the_facts_arrive() {
        let mut m = SetupModel::new();
        assert_eq!(m.step(), None);
        assert!(!m.next_enabled());
        assert_eq!(m.next(), Action::none());
        assert_eq!(m.back(), Action::none());
        assert!(m.pills().is_empty());
    }

    #[test]
    fn the_start_step_comes_from_the_program() {
        let mut facts = init();
        facts.start = 3;
        let mut m = SetupModel::new();
        let requests = m.apply(GuiEvent::SetupInit(Box::new(facts)));
        assert_eq!(m.step(), Some(StepId::Microphone));
        assert_eq!(
            requests,
            [Request::ListMics],
            "the microphone list is asked for"
        );
        let mut facts = init();
        facts.start = 99;
        m.apply(GuiEvent::SetupInit(Box::new(facts)));
        assert_eq!(m.step(), Some(StepId::Done), "kept inside the list");
    }

    #[test]
    fn the_welcome_page_starts_setup_or_says_not_now() {
        let mut m = loaded();
        assert!(m.not_now_visible() && !m.back_visible());
        assert_eq!(m.next_label(), "Let\u{2019}s start");
        let action = m.next();
        assert_eq!(action.requests[0], Request::Started);
        assert_eq!(action.requests[1], Request::AudioStop);
        assert_eq!(m.step(), Some(StepId::Key));
        assert!(!m.not_now_visible() && m.back_visible());

        let mut m = loaded();
        let action = m.not_now();
        assert_eq!(action.requests, [Request::Dismiss]);
        assert!(action.close);
    }

    #[test]
    fn the_key_and_the_downloads_cannot_be_skipped() {
        let mut m = loaded();
        m.next();
        assert_eq!(m.step(), Some(StepId::Key));
        assert!(!m.next_enabled());
        assert_eq!(m.next(), Action::none());
        assert_eq!(m.step(), Some(StepId::Key));
        m.needs_key = false;
        assert!(m.next_enabled());
        assert_eq!(m.next_label(), "Next");
        m.next();
        assert_eq!(m.step(), Some(StepId::Models));
        assert!(!m.next_enabled(), "the models are missing");
        assert_eq!(m.next(), Action::none());
    }

    #[test]
    fn a_key_is_checked_then_trusted_only_if_it_works() {
        let mut m = loaded();
        m.apply(GuiEvent::Goto("key".into()));
        assert_eq!(m.submit_key("   "), None);
        assert_eq!(m.key.message.as_ref().map(|l| l.tone), Some(Tone::Bad));
        let request = m.submit_key("  sk-abcdef123456 ").expect("request");
        assert_eq!(
            request,
            Request::SaveKey {
                provider: "deepseek".into(),
                key: Secret::new("sk-abcdef123456".into())
            }
        );
        assert!(m.key.checking);
        assert_eq!(m.submit_key("another"), None, "one check at a time");
        m.apply(GuiEvent::KeyResult {
            provider: "deepseek".into(),
            outcome: Outcome::failure("The service refused it."),
        });
        assert!(!m.key.checking && m.needs_key());
        assert_eq!(m.key.message.as_ref().map(|l| l.tone), Some(Tone::Bad));
        m.submit_key("sk-abcdef123456");
        m.apply(GuiEvent::KeyResult {
            provider: "other".into(),
            outcome: Outcome::success("Saved."),
        });
        assert!(m.needs_key(), "a key for another service changes nothing");
        m.apply(GuiEvent::KeyResult {
            provider: "deepseek".into(),
            outcome: Outcome::success("Your key works and is saved."),
        });
        assert!(!m.needs_key() && m.next_enabled());
        assert!(m.is_done(StepId::Key));
    }

    #[test]
    fn the_key_page_depends_on_the_service() {
        let mut m = loaded();
        assert_eq!(
            m.key_page(),
            Some(Request::OpenLink {
                link: Link::DeepseekKeys
            })
        );
        let mut facts = init();
        facts.status.provider = "groq".into();
        m.apply(GuiEvent::SetupInit(Box::new(facts)));
        assert_eq!(
            m.key_page(),
            Some(Request::OpenProviderPage {
                provider: "groq".into()
            })
        );
        let mut facts = init();
        facts.has_key_page = false;
        m.apply(GuiEvent::SetupInit(Box::new(facts)));
        assert_eq!(m.key_page(), None);
    }

    #[test]
    fn downloads_show_each_model_and_a_total() {
        let mut m = loaded();
        assert_eq!(m.downloads.button_label(), "Download 400 MB");
        assert_eq!(m.downloads.total_fill(), 0.0);
        assert_eq!(m.download(), Some(Request::DownloadModels));
        assert!(m.downloads.running && !m.downloads.button_enabled());
        assert_eq!(m.download(), None, "no second run");
        m.apply(GuiEvent::Model {
            id: "a".into(),
            state: ModelState::Downloading(50),
        });
        assert_eq!(m.downloads.rows[0].state_label().0, "50%");
        assert_eq!(m.downloads.rows[1].state_label().0, "Waiting");
        // Model a is 300 of 400 MB: half of it is 37.5 percent.
        assert!((m.downloads.total_fill() - 37.5).abs() < 0.01);
        m.apply(GuiEvent::Model {
            id: "a".into(),
            state: ModelState::Done,
        });
        m.apply(GuiEvent::Model {
            id: "b".into(),
            state: ModelState::Failed("no network".into()),
        });
        assert_eq!(
            m.downloads.rows[0].state_label(),
            ("Ready".into(), Tone::Good)
        );
        assert_eq!(
            m.downloads.rows[1].state_label(),
            ("Failed".into(), Tone::Bad)
        );
        m.apply(GuiEvent::ModelsDone(Outcome::failure("")));
        assert!(!m.downloads.running && m.downloads.failed);
        assert_eq!(m.downloads.button_label(), "Try again");
        assert!(
            m.downloads
                .message
                .as_ref()
                .is_some_and(|l| l.text.contains("internet"))
        );
        // Trying again clears the failure.
        assert_eq!(m.download(), Some(Request::DownloadModels));
        assert!(m.downloads.rows[1].error.is_none() && m.downloads.message.is_none());
        m.apply(GuiEvent::Model {
            id: "b".into(),
            state: ModelState::Done,
        });
        m.apply(GuiEvent::ModelsDone(Outcome::done()));
        assert!(m.downloads.all_installed());
        assert_eq!(m.downloads.button_label(), "All downloaded");
        assert!(!m.downloads.button_enabled());
        assert_eq!(m.downloads.total_fill(), 100.0);
        assert!(m.is_done(StepId::Models));
        assert_eq!(
            m.downloads.message.as_ref().map(|l| l.tone),
            Some(Tone::Good)
        );
    }

    #[test]
    fn downloads_keep_counting_while_another_step_is_shown() {
        let mut m = loaded();
        m.download();
        m.apply(GuiEvent::Goto("welcome".into()));
        m.apply(GuiEvent::Model {
            id: "a".into(),
            state: ModelState::Downloading(10),
        });
        assert_eq!(m.downloads.rows[0].pct, 10);
        assert!(m.downloads.running);
    }

    #[test]
    fn the_microphone_test_saves_the_choice_and_marks_the_step_done() {
        let mut m = at(StepId::Microphone);
        assert_eq!(m.next_label(), "Skip");
        m.apply(GuiEvent::Mics(vec!["USB mic".into()]));
        assert_eq!(m.mic.choices(), [DEFAULT_MIC, "USB mic"]);
        m.choose_mic("USB mic");
        let requests = m.test_mic();
        assert_eq!(
            requests,
            [
                Request::SetInputDevice {
                    device: "USB mic".into()
                },
                Request::MicStart {
                    device: "USB mic".into()
                }
            ]
        );
        assert!(m.mic.testing);
        assert!(m.test_mic().is_empty(), "no second test");
        m.apply(GuiEvent::Level(0.6));
        assert_eq!(m.level, 0.6);
        let after = m.apply(GuiEvent::MicResult {
            outcome: Outcome::success("Emily can hear you."),
            peak: 0.6,
        });
        assert_eq!(
            after,
            [Request::StepDone {
                step: "microphone".into()
            }]
        );
        assert!(m.mic.tried && !m.mic.testing && m.level == 0.0);
        assert_eq!(m.next_label(), "Next", "done steps are not skipped");
        m.choose_mic(DEFAULT_MIC);
        assert_eq!(m.mic.selected, "");
    }

    #[test]
    fn a_silent_microphone_is_not_done() {
        let mut m = at(StepId::Microphone);
        m.test_mic();
        let after = m.apply(GuiEvent::MicResult {
            outcome: Outcome::failure("Emily hears nothing."),
            peak: 0.0,
        });
        assert!(after.is_empty() && !m.is_done(StepId::Microphone));
        assert_eq!(m.mic.message.as_ref().map(|l| l.tone), Some(Tone::Bad));
        // A result nobody asked for (the test was left) is ignored.
        let mut m = at(StepId::Microphone);
        m.apply(GuiEvent::MicResult {
            outcome: Outcome::success("late"),
            peak: 1.0,
        });
        assert!(m.mic.message.is_none());
    }

    #[test]
    fn a_selected_microphone_that_is_unplugged_stays_in_the_list() {
        let mut facts = init();
        facts.input_device = "Old mic".into();
        let mut m = SetupModel::new();
        m.apply(GuiEvent::SetupInit(Box::new(facts)));
        m.apply(GuiEvent::Mics(vec!["USB mic".into()]));
        assert_eq!(m.mic.choices(), [DEFAULT_MIC, "USB mic", "Old mic"]);
        assert_eq!(m.mic.selected_name(), "Old mic");
    }

    #[test]
    fn leaving_a_step_stops_the_microphone_and_the_next_step_starts_clean() {
        let mut m = at(StepId::Microphone);
        m.test_mic();
        let action = m.next();
        assert_eq!(
            action.requests,
            [
                Request::StepSkipped {
                    step: "microphone".into()
                },
                Request::AudioStop
            ]
        );
        assert_eq!(m.step(), Some(StepId::Wake));
        let back = m.back();
        assert_eq!(back.requests, [Request::AudioStop, Request::ListMics]);
        assert!(!m.mic.testing && m.mic.message.is_none());
    }

    #[test]
    fn the_wake_test_hears_or_times_out() {
        let mut m = at(StepId::Wake);
        assert_eq!(m.wake_test(), Some(Request::WakeTest));
        assert!(m.wake.busy());
        assert_eq!(m.wake_test(), None);
        assert_eq!(m.wake_train(), None, "not while listening");
        assert_eq!(
            m.wake.message.as_ref().map(|l| l.text.as_str()),
            Some("Say \u{201C}Hey Emily\u{201D}\u{2026}")
        );
        assert!(
            m.apply(GuiEvent::WakeResult(WakeOutcome::Timeout))
                .is_empty()
        );
        assert_eq!(m.wake.message.as_ref().map(|l| l.tone), Some(Tone::Warn));
        assert!(m.wake.tried && !m.wake.busy());
        m.wake_test();
        m.apply(GuiEvent::WakeResult(WakeOutcome::NoModel));
        assert!(
            m.wake
                .message
                .as_ref()
                .is_some_and(|l| l.text.contains("downloads"))
        );
        m.wake_test();
        m.apply(GuiEvent::WakeResult(WakeOutcome::Error(String::new())));
        assert_eq!(
            m.wake.message.as_ref().map(|l| l.text.as_str()),
            Some("That did not work.")
        );
        m.wake_test();
        let after = m.apply(GuiEvent::WakeResult(WakeOutcome::Heard));
        assert_eq!(
            after,
            [Request::StepDone {
                step: "wake".into()
            }]
        );
        assert!(m.is_done(StepId::Wake));
    }

    #[test]
    fn wake_training_walks_through_its_prompts() {
        let mut m = at(StepId::Wake);
        assert_eq!(m.wake_train(), Some(Request::WakeTrain));
        assert_eq!(
            m.wake.training.as_ref().map(|t| t.prompt.as_str()),
            Some("Getting ready\u{2026}")
        );
        m.apply(GuiEvent::TrainSay("Hey Emily".into()));
        m.apply(GuiEvent::TrainRecording);
        let t = m.wake.training.clone().expect("training");
        assert_eq!(t.prompt, "Hey Emily");
        assert_eq!(t.note.map(|l| l.tone), Some(Tone::Warn));
        m.apply(GuiEvent::TrainLearning);
        assert_eq!(
            m.wake.training.as_ref().map(|t| t.prompt.as_str()),
            Some("Learning your voice\u{2026}")
        );
        let after = m.apply(GuiEvent::TrainDone(Outcome::success(
            "Done. Emily now knows how you say it.",
        )));
        assert_eq!(
            after,
            [Request::StepDone {
                step: "wake".into()
            }]
        );
        assert!(!m.wake.busy());
        assert_eq!(
            m.wake.training.as_ref().map(|t| t.prompt.as_str()),
            Some("Done.")
        );
        // Training that failed is not done.
        let mut m = at(StepId::Wake);
        m.wake_train();
        assert!(
            m.apply(GuiEvent::TrainDone(Outcome::failure("No sound.")))
                .is_empty()
        );
        assert_eq!(
            m.wake.training.as_ref().map(|t| t.prompt.as_str()),
            Some("That did not work.")
        );
        assert!(!m.is_done(StepId::Wake));
    }

    #[test]
    fn enrollment_sentences_are_read_out_of_the_voice_flow() {
        let s = parse_sentence("[2/6]  Read this aloud:\n    \u{201C}The sun is up.\u{201D}")
            .expect("sentence");
        assert_eq!(
            s,
            Sentence {
                quote: "The sun is up.".into(),
                number: 2,
                total: 6,
                again: false
            }
        );
        let s = parse_sentence("[again 5/6]  Read this aloud: \u{201C}Hello there.\u{201D}")
            .expect("sentence");
        assert!(s.again && s.number == 5 && s.total == 6);
        assert_eq!(
            parse_sentence("That was too short. Please read the whole sentence."),
            None
        );
        assert_eq!(parse_sentence("[1/6] no quote"), None);
        assert_eq!(parse_sentence("\u{201C}quote\u{201D} but no place"), None);
        assert_eq!(parse_sentence("[x/6] \u{201C}a\u{201D}"), None);
    }

    #[test]
    fn enrollment_goes_through_its_phases() {
        let mut m = at(StepId::Voice);
        assert!(!m.voice.panel_visible());
        assert_eq!(m.voice_intro().1, Tone::Muted);
        assert!(m.voice_intro().0.contains("6 short sentences"));
        assert_eq!(m.enroll_go(), None, "nothing to record yet");
        assert_eq!(m.enroll_start(), Some(Request::EnrollStart));
        assert!(m.busy() && !m.next_enabled(), "no leaving while enrolling");
        assert_eq!(m.enroll_start(), None);
        assert!(m.voice.panel_visible() && !m.voice.record_visible());
        m.apply(GuiEvent::EnrollModel(40));
        assert_eq!(
            m.voice.message.as_ref().map(|l| l.text.as_str()),
            Some("Downloading the voice model\u{2026} 40%")
        );
        m.apply(GuiEvent::EnrollModel(100));
        assert_eq!(
            m.voice.message.as_ref().map(|l| l.text.as_str()),
            Some("Ready.")
        );
        m.apply(GuiEvent::EnrollSay(
            "[3/6]  Read this aloud:\n \u{201C}Words.\u{201D}".into(),
        ));
        assert_eq!(m.voice.progress, 2.0 / 6.0 * 100.0);
        m.apply(GuiEvent::EnrollReady);
        assert!(m.voice.record_visible() && m.voice.record_enabled());
        assert_eq!(m.enroll_go(), Some(Request::EnrollGo));
        assert!(!m.voice.record_enabled());
        m.apply(GuiEvent::EnrollRecording);
        assert_eq!(m.voice.phase, VoicePhase::Recording);
        m.apply(GuiEvent::Level(0.5));
        m.apply(GuiEvent::EnrollCaptured);
        assert_eq!(m.level, 0.0);
        assert!(m.voice.message.is_none());
        // A hint such as "too short" is a warning, and the sentence stays.
        m.apply(GuiEvent::EnrollSay(
            "That was too short. Please read the whole sentence.".into(),
        ));
        assert_eq!(m.voice.message.as_ref().map(|l| l.tone), Some(Tone::Warn));
        assert_eq!(m.voice.sentence.as_ref().map(|s| s.number), Some(3));
        let after = m.apply(GuiEvent::EnrollDone(EnrollEnd::Done(
            "Your voice is saved.".into(),
        )));
        assert_eq!(
            after,
            [Request::StepDone {
                step: "voice".into()
            }]
        );
        assert!(m.voice.has_voice && !m.busy() && m.next_enabled());
        assert_eq!(m.voice.progress, 100.0);
        assert!(m.voice.sentence.is_none());
        assert_eq!(m.voice_intro().1, Tone::Good);
    }

    #[test]
    fn enrollment_can_be_stopped_or_fail() {
        let mut m = at(StepId::Voice);
        assert_eq!(m.enroll_stop(), None);
        m.enroll_start();
        assert_eq!(m.enroll_stop(), Some(Request::AudioStop));
        assert!(
            m.apply(GuiEvent::EnrollDone(EnrollEnd::Cancelled))
                .is_empty()
        );
        assert_eq!(
            m.voice.message.as_ref().map(|l| l.text.as_str()),
            Some("Stopped. Nothing was saved.")
        );
        assert!(!m.busy() && !m.voice.has_voice);
        m.enroll_start();
        m.apply(GuiEvent::EnrollDone(EnrollEnd::Failed(
            "No microphone.".into(),
        )));
        assert_eq!(
            m.voice.message.as_ref().map(|l| (l.text.as_str(), l.tone)),
            Some(("No microphone.", Tone::Bad))
        );
        // News of a stopped enrollment that arrives late is ignored.
        m.apply(GuiEvent::EnrollSay("[1/6] \u{201C}x\u{201D}".into()));
        assert!(m.voice.sentence.is_none() && !m.busy());
    }

    #[test]
    fn a_saved_voice_can_be_forgotten() {
        let mut facts = init();
        facts.has_voice = true;
        let mut m = SetupModel::new();
        m.apply(GuiEvent::SetupInit(Box::new(facts)));
        m.apply(GuiEvent::Goto("voice".into()));
        assert!(m.voice.has_voice);
        assert_eq!(m.forget_voice(), Some(Request::VoiceForget));
        assert_eq!(m.forget_voice(), None, "one at a time");
        assert_eq!(m.enroll_start(), None, "not while forgetting");
        m.apply(GuiEvent::VoiceForgotten(Outcome::failure("Locked.")));
        assert!(m.voice.has_voice && !m.voice.forgetting);
        assert_eq!(m.voice.message.as_ref().map(|l| l.tone), Some(Tone::Bad));
        m.forget_voice();
        m.apply(GuiEvent::VoiceForgotten(Outcome::done()));
        assert!(!m.voice.has_voice);
        assert!(m.voice_intro().0.contains("forgotten"));
        assert_eq!(m.forget_voice(), None, "nothing to forget");
    }

    #[test]
    fn microsoft_sign_in_shows_a_code_then_the_account() {
        let mut facts = init();
        facts.windows = true;
        facts.steps.insert(6, step(StepId::Microsoft, false));
        let mut m = SetupModel::new();
        m.apply(GuiEvent::SetupInit(Box::new(facts)));
        m.apply(GuiEvent::Goto("microsoft".into()));
        assert_eq!(m.sign_in("  "), None);
        assert_eq!(
            m.microsoft.message.as_ref().map(|l| l.tone),
            Some(Tone::Bad)
        );
        assert_eq!(
            m.sign_in(" abc-123 "),
            Some(Request::MicrosoftSignIn {
                client_id: "abc-123".into()
            })
        );
        assert_eq!(m.sign_in("abc-123"), None);
        m.apply(GuiEvent::MicrosoftCode(DeviceCode {
            url: "https://microsoft.com/devicelogin".into(),
            code: "ABCD1234".into(),
            minutes: 15,
        }));
        assert_eq!(
            m.microsoft.code.as_ref().map(|c| c.code.as_str()),
            Some("ABCD1234")
        );
        let after = m.apply(GuiEvent::MicrosoftResult(Outcome::success(
            "ada@example.com",
        )));
        assert_eq!(
            after,
            [Request::StepDone {
                step: "microsoft".into()
            }]
        );
        assert!(m.microsoft.signed_in && m.microsoft.code.is_none());
        assert_eq!(
            m.microsoft.message.as_ref().map(|l| l.text.as_str()),
            Some("Signed in as ada@example.com.")
        );
        m.sign_in("abc-123");
        m.apply(GuiEvent::MicrosoftResult(Outcome::failure("Expired.")));
        assert!(!m.microsoft.signing_in);
        assert_eq!(
            m.microsoft.message.as_ref().map(|l| l.tone),
            Some(Tone::Bad)
        );
    }

    /// The facts as Windows sends them: the steps `plan` makes there, the Windows key store.
    fn windows_model() -> SetupModel {
        let mut facts = init();
        facts.windows = true;
        facts.keystore = "Windows Credential Manager".into();
        facts.hotkey = "Alt+Space".into();
        facts.steps = super::super::status::plan(
            &facts.status,
            &super::super::status::Progress::default(),
            super::super::status::Facts::default(),
            true,
        );
        let mut m = SetupModel::new();
        m.apply(GuiEvent::SetupInit(Box::new(facts)));
        m
    }

    #[test]
    fn windows_speaks_of_the_system_tray_and_offers_the_microphone_settings() {
        let win = windows_model();
        assert_eq!(win.icon_place(), "system tray");
        assert!(
            win.mic_intro()
                .contains("Let desktop apps access your microphone")
        );
        assert!(!win.mic_intro().contains("say yes"));
        assert_eq!(win.mic_settings_link(), Some(Link::MicrophoneSettings));
        let mac = loaded();
        assert_eq!(mac.icon_place(), "menu bar");
        assert!(mac.mic_intro().contains("say yes"));
        assert_eq!(mac.mic_settings_link(), None);
        // Before the facts arrive nothing Windows-only is offered.
        assert_eq!(SetupModel::new().mic_settings_link(), None);
    }

    #[test]
    fn windows_has_the_microsoft_step_between_the_voice_and_login() {
        let m = windows_model();
        let ids: Vec<StepId> = m.steps().iter().map(|s| s.id).collect();
        let at = ids
            .iter()
            .position(|id| *id == StepId::Microsoft)
            .expect("the Microsoft step is there on Windows");
        assert_eq!(ids[at - 1], StepId::Voice);
        assert_eq!(ids[at + 1], StepId::Login);
        assert!(m.steps()[at].skippable, "the Microsoft account is optional");
        assert!(!loaded().steps().iter().any(|s| s.id == StepId::Microsoft));
        assert_eq!(
            m.init().map(|i| i.keystore.as_str()),
            Some("Windows Credential Manager")
        );
    }

    #[test]
    fn on_windows_the_microsoft_step_can_be_skipped_to_login() {
        let mut m = windows_model();
        m.needs_key = false;
        for row in &mut m.downloads.rows {
            row.installed = true;
        }
        m.apply(GuiEvent::Goto("microsoft".into()));
        assert_eq!(m.step(), Some(StepId::Microsoft));
        assert!(m.next_enabled(), "nothing stops the person here");
        let action = m.next();
        assert!(
            action.requests.contains(&Request::StepSkipped {
                step: "microsoft".into()
            }),
            "{action:?}"
        );
        assert_eq!(m.step(), Some(StepId::Login));
    }

    #[test]
    fn login_is_set_when_leaving_its_step() {
        let mut m = at(StepId::Login);
        assert!(m.login, "the box starts ticked");
        assert_eq!(m.next_label(), "Next");
        m.login = false;
        let action = m.next();
        assert_eq!(action.requests[0], Request::SetLogin { on: false });
        assert_eq!(
            action.requests[1],
            Request::StepDone {
                step: "login".into()
            }
        );
        assert_eq!(m.step(), Some(StepId::Done));
        m.apply(GuiEvent::LoginResult {
            outcome: Outcome::failure("No permission."),
            on: false,
        });
        assert_eq!(m.note.as_ref().map(|l| l.tone), Some(Tone::Bad));
    }

    #[test]
    fn the_last_page_finishes_and_closes() {
        let mut m = at(StepId::Done);
        assert_eq!(m.next_label(), "Finish");
        let action = m.next();
        assert_eq!(action.requests, [Request::Finish, Request::Close]);
        assert!(action.close);
    }

    #[test]
    fn skipping_is_recorded_only_for_steps_that_may_be_skipped() {
        let mut m = at(StepId::Voice);
        let action = m.next();
        assert_eq!(
            action.requests[0],
            Request::StepSkipped {
                step: "voice".into()
            }
        );
        let mut m = at(StepId::Voice);
        m.finished.insert(StepId::Voice);
        let action = m.next();
        assert_eq!(action.requests, [Request::AudioStop]);
    }

    #[test]
    fn the_row_of_steps_shows_where_you_are_and_what_is_done() {
        let mut m = loaded();
        let pills = m.pills();
        assert_eq!(pills.len(), 6, "no first or last page");
        assert!(pills.iter().all(|p| p.state == PillState::Todo));
        m.apply(GuiEvent::Goto("models".into()));
        m.finished.insert(StepId::Key);
        let pills = m.pills();
        assert_eq!(pills[0].state, PillState::Done);
        assert_eq!(pills[1].state, PillState::Now);
        assert_eq!(pills[1].title, "Downloads");
        assert!(!m.is_done(StepId::Welcome) && !m.is_done(StepId::Done));
    }

    #[test]
    fn steps_done_on_the_computer_show_as_done() {
        let mut facts = init();
        facts.steps[1].done = true;
        let mut m = SetupModel::new();
        m.apply(GuiEvent::SetupInit(Box::new(facts)));
        assert!(m.is_done(StepId::Key));
    }

    #[test]
    fn goto_an_unknown_step_changes_nothing() {
        let mut m = at(StepId::Wake);
        assert!(m.apply(GuiEvent::Goto("nonsense".into())).is_empty());
        assert_eq!(m.step(), Some(StepId::Wake));
        assert!(
            m.apply(GuiEvent::Goto("voice".into()))
                .contains(&Request::AudioStop)
        );
        assert_eq!(m.step(), Some(StepId::Voice));
    }

    #[test]
    fn notices_and_fatal_errors_are_kept_and_notices_go_with_the_step() {
        let mut m = at(StepId::Microphone);
        m.apply(GuiEvent::Notice("Could not save.".into()));
        assert_eq!(m.note.as_ref().map(|l| l.tone), Some(Tone::Warn));
        m.back();
        assert!(m.note.is_none());
        m.apply(GuiEvent::Fatal("broken config".into()));
        assert_eq!(m.fatal.as_deref(), Some("broken config"));
        // Events for the Settings window change nothing.
        let before = m.index();
        m.apply(GuiEvent::Folder("/x".into()));
        assert_eq!(m.index(), before);
    }
}
