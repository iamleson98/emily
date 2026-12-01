//! The menu-bar shell: gpui's event loop, the tray icon, the global hotkey and the windows.
//!
//! macOS requires all of this on the main thread, and gpui owns that thread's event loop, so
//! the shell lives here and the orchestrator runs on the tokio runtime. They talk through an
//! [`InputSender`] (shell to orchestrator) and a channel of [`ShellMsg`] (everything else to the
//! shell). One foreground task owns the shell's state and handles the messages one at a time,
//! so nothing here is shared or locked. Hotkey events go straight from the hotkey callback to
//! the orchestrator, stamped with the time of the key event.
//!
//! An idle shell sleeps: the task waits on the channel and sets a timer only while the icon
//! animates or the overlay has a deadline.
//!
//! What the menu shows is decided by [`TrayModel`](crate::tray::TrayModel); this module only
//! carries events to it and menu clicks back.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Result;
use emily_core::Config;
use emily_core::config::AssistantMode;
use futures::StreamExt;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use futures::future::{Either, select};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState, hotkey::HotKey};
use gpui_kit::{ActivationPolicy, App, AsyncApp, QuitMode};
use tray_icon::menu::MenuEvent;
use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};

use crate::cli::{Ctx, RunArgs, login_item};
use crate::gui::tasks::Backend;
use crate::gui::{Gui, GuiKind, GuiMsg};
use crate::orchestrator::{Input, InputSender, Orchestrator, input_channel, spawn_signal_handler};
use crate::overlay::Overlay;
use crate::runtime::{Needs, Runtime};
use crate::tray::{
    MenuAction, TrayModel, TrayView, edit_config, open_memory_folder, open_workspace, parse_hotkey,
    toggled_trust,
};
use crate::ui::{UiEvent, UiSink};

/// Everything the shell's task can be woken with.
#[derive(Debug)]
enum ShellMsg {
    Ui(UiEvent),
    Menu(MenuEvent),
    /// The menu-bar icon itself was clicked.
    Icon(TrayIconEvent),
    /// A window (or its background work) wants something done.
    Gui(GuiMsg),
    /// Read the config file again and apply it (after the Settings window saved).
    ReloadConfig,
}

/// The sending half of the shell's channel. Cheap to clone; usable from any thread.
#[derive(Clone)]
struct ShellTx(UnboundedSender<ShellMsg>);

impl ShellTx {
    fn send(&self, msg: ShellMsg) {
        // A closed channel means the shell is gone: nobody is left to tell.
        let _ = self.0.unbounded_send(msg);
    }
}

/// Forwards orchestrator events to the shell.
struct ShellSink(ShellTx);

impl UiSink for ShellSink {
    fn emit(&self, event: UiEvent) {
        // Streamed reply text is only for the terminal; the shell never shows it.
        if matches!(event, UiEvent::AssistantDelta(_)) {
            return;
        }
        self.0.send(ShellMsg::Ui(event));
    }
}

/// How long a quit from macOS waits for the orchestrator's shutdown (it saves memories and
/// unloads the models) before the process leaves anyway.
const QUIT_BUDGET: Duration = Duration::from_secs(8);

/// Set once the orchestrator has ended; the main thread can wait for it.
#[derive(Default)]
struct Finished {
    done: Mutex<bool>,
    changed: std::sync::Condvar,
}

impl Finished {
    fn set(&self) {
        *self.done.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.changed.notify_all();
    }

    fn is_set(&self) -> bool {
        *self.done.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait up to `budget` for [`Finished::set`]; true when it was set.
    fn wait(&self, budget: Duration) -> bool {
        let guard = self.done.lock().unwrap_or_else(PoisonError::into_inner);
        let (guard, _) = self
            .changed
            .wait_timeout_while(guard, budget, |done| !*done)
            .unwrap_or_else(PoisonError::into_inner);
        *guard
    }
}

/// End the process without running C++ static destructors (`exit` would, and the speech
/// model's GPU library aborts in one while a model is still loaded).
#[allow(unsafe_code)] // One libc call; the only unsafe in this crate.
fn leave_now() -> ! {
    unsafe extern "C" {
        fn _exit(code: i32) -> !;
    }
    // SAFETY: `_exit` takes no pointers and never returns.
    unsafe { _exit(0) }
}

/// The hotkey: the manager that holds the registration, and what is registered now.
struct Hotkey {
    manager: Option<GlobalHotKeyManager>,
    current: HotKey,
    /// The id the callback compares against; it is updated when the key changes.
    id: Arc<AtomicU32>,
}

impl Hotkey {
    /// Register `key`. On failure the message is for the status line.
    fn start(key: HotKey, inputs: &InputSender) -> (Self, Option<String>) {
        let id = Arc::new(AtomicU32::new(key.id()));
        {
            let inputs = inputs.clone();
            let id = Arc::clone(&id);
            GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
                if event.id() != id.load(Ordering::Relaxed) {
                    return;
                }
                inputs.send(match event.state() {
                    HotKeyState::Pressed => Input::HotkeyDown,
                    HotKeyState::Released => Input::HotkeyUp,
                });
            }));
        }
        let manager = match GlobalHotKeyManager::new() {
            Ok(m) => Some(m),
            Err(e) => {
                tracing::error!("global hotkeys are unavailable: {e}");
                None
            }
        };
        let mut notice = None;
        if let Some(m) = &manager
            && let Err(e) = m.register(key)
        {
            tracing::error!("could not register the hotkey: {e}");
            notice = Some(format!(
                "Could not register the hotkey ({e}); use the Talk menu item."
            ));
        }
        (
            Self {
                manager,
                current: key,
                id,
            },
            notice,
        )
    }

    /// Switch to `spec` (the config changed). The old key stays if the new one is refused.
    /// Returns a warning for the status line.
    fn change(&mut self, spec: &str) -> Option<String> {
        let (key, warning) = parse_hotkey(spec);
        if let Some(m) = &self.manager {
            let _ = m.unregister(self.current);
            match m.register(key) {
                Ok(()) => {
                    self.current = key;
                    self.id.store(key.id(), Ordering::Relaxed);
                }
                Err(e) => {
                    tracing::error!("could not register the new hotkey: {e}");
                    let _ = m.register(self.current);
                }
            }
        }
        warning
    }
}

/// What the loop does after a message.
#[derive(Debug, PartialEq, Eq)]
enum Flow {
    Continue,
    /// Leave gpui's loop.
    Quit,
}

/// The shell's state. Owned by one foreground task; main thread only.
struct Shell {
    view: Option<TrayView>,
    hotkey: Hotkey,
    overlay: Overlay,
    gui: Gui,
    inputs: InputSender,
    config_path: std::path::PathBuf,
    cfg: Config,
    /// The orchestrator has loaded everything.
    ready: bool,
}

impl Shell {
    /// Show a one-line message in the menu.
    fn notice(&mut self, text: String) {
        if let Some(v) = self.view.as_mut() {
            v.set_notice(Some(text));
        }
    }

    /// The soonest time the loop must run again by itself.
    fn next_wake(&self) -> Option<Instant> {
        let icon = self.view.as_ref().and_then(|v| v.next_frame);
        match (self.overlay.next_wake(), icon) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Timers: the overlay's deadlines and the next icon frame.
    fn tick(&mut self, now: Instant, cx: &mut App) {
        self.overlay.poll(now, cx);
        if let Some(v) = self.view.as_mut() {
            v.tick(now);
        }
    }

    fn handle(&mut self, msg: ShellMsg, now: Instant, cx: &mut App) -> Flow {
        match msg {
            ShellMsg::Gui(msg) => self.on_gui(msg, cx),
            ShellMsg::Ui(event) => {
                if matches!(event, UiEvent::Quit) {
                    return Flow::Quit;
                }
                if matches!(event, UiEvent::Ready) {
                    self.ready = true;
                }
                self.overlay.handle(&event, now, cx);
                if let Some(v) = self.view.as_mut() {
                    if let UiEvent::Level(level) = event {
                        v.on_level(level);
                    }
                    v.apply(&event);
                }
            }
            ShellMsg::Icon(TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }) => {
                // Like clicking Siri: starts a conversation, or ends the one in progress.
                self.talk();
            }
            ShellMsg::Icon(_) => {}
            ShellMsg::Menu(event) => {
                let action = self.view.as_ref().and_then(|v| v.ids.action(&event.id));
                return self.on_action(action, cx);
            }
            ShellMsg::ReloadConfig => return self.on_action(Some(MenuAction::ReloadConfig), cx),
        }
        Flow::Continue
    }

    /// Start a conversation, or end the one in progress.
    fn talk(&self) {
        if let Some(v) = self.view.as_ref() {
            self.inputs.send(if v.model.is_active() {
                Input::Cancel
            } else {
                Input::Toggle
            });
        }
    }

    fn on_gui(&mut self, msg: GuiMsg, cx: &mut App) {
        match msg {
            GuiMsg::Event(kind, event) => self.gui.deliver(kind, event, cx),
            GuiMsg::Close(kind) => self.gui.close(kind, cx),
            GuiMsg::OpenSetup(step) => {
                self.gui.backend().set_start_at(step);
                self.open_window(GuiKind::Setup, cx);
            }
            // Turned into `ShellMsg::ReloadConfig` before it gets here.
            GuiMsg::ConfigSaved => {}
        }
    }

    fn open_window(&mut self, kind: GuiKind, cx: &mut App) {
        if let Err(e) = self.gui.open(kind, cx) {
            self.notice(format!("Could not open {kind:?}: {e:#}"));
        }
    }

    fn starting_notice(&mut self) {
        let name = self
            .view
            .as_ref()
            .map(|v| v.model.name.clone())
            .unwrap_or_default();
        self.notice(format!("{name} is still starting; try again in a moment."));
    }

    fn on_action(&mut self, mut action: Option<MenuAction>, cx: &mut App) -> Flow {
        // Trust mode: write the new value into the config file (comments stay), then reload it
        // like "Reload Config" does.
        if action == Some(MenuAction::ToggleTrust) {
            action = match toggled_trust(&self.config_path, self.cfg.agent.trust) {
                Ok(_) => Some(MenuAction::ReloadConfig),
                Err(e) => {
                    self.notice(format!("Could not change trust mode: {e:#}"));
                    // The menu flipped the tick by itself: put it back.
                    if let Some(v) = self.view.as_ref() {
                        v.trust.set_checked(self.cfg.agent.trust);
                    }
                    None
                }
            };
        }
        match action {
            Some(MenuAction::Talk) => self.talk(),
            Some(MenuAction::SetMode(mode)) => self.set_mode(mode),
            Some(MenuAction::TrainWake) => {
                if self.ready {
                    self.inputs.send(Input::TrainWake);
                } else {
                    self.starting_notice();
                }
            }
            Some(MenuAction::OpenSetup) => {
                self.gui.backend().set_start_at(None);
                self.open_window(GuiKind::Setup, cx);
            }
            Some(MenuAction::OpenSettings) => self.open_window(GuiKind::Settings, cx),
            Some(MenuAction::OpenWorkspace) => open_workspace(&self.cfg),
            Some(MenuAction::OpenMemory) => open_memory_folder(),
            Some(MenuAction::EditConfig) => edit_config(&self.config_path),
            Some(MenuAction::ToggleLogin) => self.toggle_login(),
            Some(MenuAction::ReloadConfig) => self.reload_config(cx),
            // Turned into a reload above.
            Some(MenuAction::ToggleTrust) | None => {}
            Some(MenuAction::Quit) => return self.quit(),
        }
        Flow::Continue
    }

    fn set_mode(&mut self, mode: AssistantMode) {
        if !self.ready {
            self.starting_notice();
            return;
        }
        self.inputs.send(Input::SetMode(mode));
        // Show the choice at once; the orchestrator confirms it.
        if let Some(v) = self.view.as_mut() {
            v.apply(&UiEvent::Mode(mode));
        }
    }

    fn toggle_login(&mut self) {
        let enable = !login_item::is_enabled();
        if let Err(e) = login_item::set_enabled(enable) {
            self.notice(format!("Start at Login failed: {e:#}"));
        }
        if let Some(v) = self.view.as_ref() {
            v.sync_login_item();
        }
    }

    fn reload_config(&mut self, cx: &mut App) {
        let new_cfg = match Config::load_from(&self.config_path) {
            Ok(c) => c,
            Err(e) => return self.notice(format!("Config error: {e}")),
        };
        if new_cfg.hotkey.key != self.cfg.hotkey.key
            && let Some(warning) = self.hotkey.change(&new_cfg.hotkey.key)
        {
            self.notice(warning);
        }
        self.overlay.set_enabled(new_cfg.assistant.overlay, cx);
        if let Some(v) = self.view.as_mut() {
            v.set_config(&new_cfg);
            v.sync_login_item();
        }
        self.cfg = new_cfg;
        self.inputs.send(Input::ReloadConfig);
    }

    /// Ask the orchestrator to shut down (it saves memories first and then reports `Quit`), or
    /// leave at once if it never started.
    fn quit(&mut self) -> Flow {
        if self.ready && self.inputs.send(Input::Shutdown) {
            self.notice("Quitting\u{2026}".into());
            Flow::Continue
        } else {
            Flow::Quit
        }
    }
}

/// Run the menu-bar app. Does not return until Emily quits.
///
/// `rt` is kept alive for the life of the process.
pub fn run(rt: tokio::runtime::Runtime, ctx: Ctx, args: RunArgs) -> Result<()> {
    let cfg = ctx.load_config()?;
    let (hotkey, hotkey_warning) = parse_hotkey(&cfg.hotkey.key);
    if let Some(w) = &hotkey_warning {
        tracing::warn!("{w}");
    }

    let (tx, rx) = unbounded();
    let tx = ShellTx(tx);
    let (inputs, receiver) = input_channel();
    let ui: Arc<dyn UiSink> = Arc::new(ShellSink(tx.clone()));

    let sender = tx.clone();
    MenuEvent::set_event_handler(Some(Arc::new(move |event| {
        sender.send(ShellMsg::Menu(event));
    })));
    let sender = tx.clone();
    TrayIconEvent::set_event_handler(Some(move |event| sender.send(ShellMsg::Icon(event))));

    // The orchestrator, on the tokio runtime. Components load in the background while the
    // menu-bar icon is already visible.
    let config_path = ctx.config_path.clone();
    let startup_cfg = Arc::new(cfg.clone());
    let finished = Arc::new(Finished::default());
    let orchestrator = {
        let ui = Arc::clone(&ui);
        let inputs_for_signals = inputs.clone();
        let config_path = config_path.clone();
        rt.spawn(async move {
            spawn_signal_handler(inputs_for_signals);
            match Runtime::build(startup_cfg, Needs::VOICE).await {
                Ok(runtime) => {
                    Orchestrator::new(
                        runtime,
                        Arc::clone(&ui),
                        receiver,
                        config_path,
                        Needs::VOICE,
                    )
                    .run()
                    .await;
                }
                Err(e) => {
                    tracing::error!("start-up failed: {e:#}");
                    ui.emit(UiEvent::Notice(format!("Startup failed: {e:#}")));
                }
            }
        })
    };
    {
        // However the orchestrator ends, the menu-bar app must not linger.
        let ui = Arc::clone(&ui);
        let finished = Arc::clone(&finished);
        rt.spawn(async move {
            let _ = orchestrator.await;
            finished.set();
            ui.emit(UiEvent::Quit);
        });
    }

    let gui = {
        let sender = tx.clone();
        let send: Arc<dyn Fn(GuiMsg) + Send + Sync> = Arc::new(move |msg| {
            // A saved setting is a reload of the config, like the menu's "Reload Config".
            sender.send(match msg {
                GuiMsg::ConfigSaved => ShellMsg::ReloadConfig,
                other => ShellMsg::Gui(other),
            });
        });
        let state_dir = emily_core::paths::data_dir().unwrap_or_default();
        Gui::new(Arc::new(Backend::new(
            rt.handle().clone(),
            config_path.clone(),
            state_dir,
            send,
        )))
    };

    let with_tray = !args.no_tray;
    let quit_inputs = inputs.clone();
    let quit_finished = Arc::clone(&finished);
    gpui_kit::application()
        // Closing the last window must not quit a menu-bar app (Windows would).
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx: &mut App| {
            // A menu-bar app: no Dock icon (macOS only; Windows has just the tray icon).
            cx.set_activation_policy(ActivationPolicy::Accessory);
            gpui_kit::init(cx);

            // macOS is quitting the app (System Settings' "Quit & Reopen" after a privacy
            // switch, log out, `quit app`): AppKit calls `exit` right after this returns.
            // Shut down properly first, or the speech model's GPU library aborts in `exit`.
            // The wait is in the body, not the future: gpui gives futures only 200 ms.
            cx.on_app_quit(move |_| {
                if !quit_finished.is_set() {
                    tracing::info!("asked to quit; shutting down first");
                    let asked = quit_inputs.send(Input::Shutdown);
                    if !(asked && quit_finished.wait(QUIT_BUDGET)) {
                        tracing::warn!("shutdown did not finish in time; leaving at once");
                        leave_now();
                    }
                }
                async {}
            })
            .detach();

            let (hotkey, hotkey_notice) = {
                let (h, notice) = Hotkey::start(hotkey, &inputs);
                (h, hotkey_warning.or(notice))
            };
            let view =
                with_tray.then(
                    || match TrayView::new(TrayModel::new(&cfg, hotkey_notice)) {
                        Ok(v) => Some(v),
                        Err(e) => {
                            tracing::error!("{e:#}");
                            None
                        }
                    },
                );
            let shell = Shell {
                view: view.flatten(),
                hotkey,
                overlay: Overlay::new(cfg.assistant.overlay, inputs.clone()),
                gui,
                inputs,
                config_path,
                cfg,
                ready: false,
            };
            // First run (no key, or models missing): the Setup window opens by itself.
            shell.gui.backend().check_first_run();
            cx.spawn(async move |cx| pump(shell, rx, cx).await).detach();
        });
    // Windows returns here once the app has quit; macOS exits inside `run`.
    finished.wait(QUIT_BUDGET);
    leave_now()
}

/// The shell's task: handle messages and timers until it is time to quit.
async fn pump(mut shell: Shell, mut rx: UnboundedReceiver<ShellMsg>, cx: &mut AsyncApp) {
    loop {
        let wait = shell
            .next_wake()
            .map(|at| at.saturating_duration_since(Instant::now()));
        let msg = match wait {
            Some(dur) => match select(rx.next(), cx.background_executor().timer(dur)).await {
                Either::Left((msg, _)) => msg,
                Either::Right(_) => {
                    cx.update(|cx| shell.tick(Instant::now(), cx));
                    continue;
                }
            },
            None => rx.next().await,
        };
        let Some(msg) = msg else { return };
        let now = Instant::now();
        let flow = cx.update(|cx| {
            let flow = shell.handle(msg, now, cx);
            shell.tick(now, cx);
            if flow == Flow::Quit {
                cx.quit();
            }
            flow
        });
        if flow == Flow::Quit {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_quit_from_macos_waits_for_the_shutdown_and_no_longer() {
        let f = Arc::new(Finished::default());
        assert!(!f.is_set());
        let t0 = Instant::now();
        assert!(!f.wait(Duration::from_millis(50)), "nothing set it");
        assert!(t0.elapsed() >= Duration::from_millis(50));
        let setter = Arc::clone(&f);
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            setter.set();
        });
        assert!(f.wait(Duration::from_secs(5)));
        assert!(f.is_set());
        h.join().expect("join");
        // Already set: no wait at all.
        assert!(f.wait(Duration::ZERO));
    }

    #[test]
    fn messages_from_any_thread_reach_the_shell_in_order() {
        let (tx, mut rx) = unbounded();
        let tx = ShellTx(tx);
        let sink = ShellSink(tx.clone());
        sink.emit(UiEvent::Ready);
        // Streamed text is for the terminal only.
        sink.emit(UiEvent::AssistantDelta("x".into()));
        let other = tx.clone();
        std::thread::spawn(move || other.send(ShellMsg::ReloadConfig))
            .join()
            .expect("join");
        assert!(matches!(rx.try_recv(), Ok(ShellMsg::Ui(UiEvent::Ready))));
        assert!(matches!(rx.try_recv(), Ok(ShellMsg::ReloadConfig)));
        assert!(rx.try_recv().is_err());
    }
}
