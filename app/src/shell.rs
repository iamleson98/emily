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
use emily_core::config::AssistantMode;
use emily_core::{AssistantState, Config};
use futures::StreamExt;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use futures::future::{Either, select};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState, hotkey::HotKey};
use gpui_kit::{ActivationPolicy, App, AsyncApp, ClipboardItem, QuitMode};
use tray_icon::menu::MenuEvent;
use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};

use crate::cli::{Ctx, RunArgs};
use crate::gui::tasks::Backend;
use crate::gui::{Gui, GuiKind, GuiMsg};
use crate::orchestrator::{Input, InputSender, Orchestrator, input_channel, spawn_signal_handler};
use crate::overlay::Overlay;
use crate::runtime::{Needs, Runtime};
use crate::tray::{MenuAction, TrayModel, TrayView, parse_hotkey};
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
    /// A one-line message from a helper thread (the health check).
    Notice(String),
    /// The "Today: ..." token line, read from the usage log on a helper thread.
    Usage(String),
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

/// End the process at once with exit status `code`, without running C++ static destructors
/// (`exit` would, and the speech model's GPU library aborts in one while a model is still
/// loaded). On Windows even `_exit` still runs every DLL's detach code (ONNX Runtime's,
/// sherpa-onnx's), which is the same crash, so the process is terminated instead.
#[allow(unsafe_code)] // One system call each.
pub(crate) fn leave_now(code: i32) -> ! {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        // SAFETY: the current-process pseudo handle is always valid; terminating ourselves
        // does not return when it works. The exit status is the code's bits.
        unsafe {
            TerminateProcess(GetCurrentProcess(), code as u32);
        }
        // Only reached if Windows refused, which it does not for the own process.
        std::process::abort()
    }
    #[cfg(not(windows))]
    {
        unsafe extern "C" {
            fn _exit(code: i32) -> !;
        }
        // SAFETY: `_exit` takes no pointers and never returns.
        unsafe { _exit(code) }
    }
}

/// The hotkey: the manager that holds the registration, and what is registered now.
pub(crate) struct Hotkey {
    manager: Option<GlobalHotKeyManager>,
    current: HotKey,
    /// The id the callback compares against; it is updated when the key changes.
    id: Arc<AtomicU32>,
    /// The system accepted the first registration.
    registered: bool,
    /// The first registration was refused because another program has the key.
    taken: bool,
}

impl Hotkey {
    /// Register `key`. On failure the message is for the status line.
    pub(crate) fn start(key: HotKey, inputs: &InputSender) -> (Self, Option<String>) {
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
        let mut taken = false;
        if let Some(m) = &manager
            && let Err(e) = m.register(key)
        {
            taken = matches!(e, global_hotkey::Error::AlreadyRegistered(_));
            tracing::error!("could not register the hotkey: {e}");
            notice = Some(format!(
                "Could not register the hotkey ({e}); use the Talk menu item."
            ));
        }
        let registered = manager.is_some() && notice.is_none();
        (
            Self {
                manager,
                current: key,
                id,
                registered,
                taken,
            },
            notice,
        )
    }

    /// The system accepted the key when it was first registered.
    pub(crate) fn is_registered(&self) -> bool {
        self.registered
    }

    /// The first registration failed because another program already has the key.
    pub(crate) fn is_taken(&self) -> bool {
        self.taken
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
    /// For helper threads to report back.
    tx: ShellTx,
    /// The tokio runtime, for helper threads that post notifications.
    runtime: tokio::runtime::Handle,
    /// When the token line was last refreshed.
    usage_read_at: Option<Instant>,
    /// A refresh that was held back by the throttle is due then.
    usage_due: Option<Instant>,
}

/// The token line is read at most this often.
const USAGE_EVERY: Duration = Duration::from_secs(30);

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
        [self.overlay.next_wake(), icon, self.usage_due]
            .into_iter()
            .flatten()
            .min()
    }

    /// Timers: the overlay's deadlines and the next icon frame.
    fn tick(&mut self, now: Instant, cx: &mut App) {
        self.overlay.poll(now, cx);
        if self.usage_due.is_some_and(|due| now >= due) {
            self.refresh_usage(now);
        }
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
                if matches!(event, UiEvent::Ready | UiEvent::State(AssistantState::Idle)) {
                    self.refresh_usage(now);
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
            ShellMsg::ReloadConfig => self.reload_config(cx),
            ShellMsg::Notice(text) => self.notice(text),
            ShellMsg::Usage(line) => {
                if let Some(v) = self.view.as_mut() {
                    v.set_usage(line);
                }
            }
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
            GuiMsg::TrainWake => self.train_wake(),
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

    fn on_action(&mut self, action: Option<MenuAction>, cx: &mut App) -> Flow {
        match action {
            Some(MenuAction::Talk) => self.talk(),
            Some(MenuAction::SetMode(mode)) => self.set_mode(mode),
            Some(MenuAction::OpenSettings) => self.open_window(GuiKind::Settings, cx),
            Some(MenuAction::ToggleMute) => self.toggle_mute(),
            Some(MenuAction::CopyAnswer) => self.copy_answer(cx),
            Some(MenuAction::Diagnose) => self.diagnose(),
            Some(MenuAction::Quit) => return self.quit(),
            None => {}
        }
        Flow::Continue
    }

    /// Pause or resume wake-word listening (clicks and the hotkey keep working).
    fn toggle_mute(&mut self) {
        if !self.ready {
            self.starting_notice();
            // The menu flipped the checkmark by itself; put it back.
            if let Some(v) = self.view.as_ref() {
                v.resync_mute();
            }
            return;
        }
        let Some(muted) = self.view.as_ref().map(|v| !v.model.muted) else {
            return;
        };
        self.inputs.send(Input::Mute(muted));
        if let Some(v) = self.view.as_mut() {
            v.set_muted(muted);
        }
    }

    /// Put Emily's last answer on the clipboard.
    fn copy_answer(&mut self, cx: &mut App) {
        let answer = self.view.as_ref().and_then(|v| v.model.last_answer.clone());
        if let Some(text) = answer {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            self.notice("Copied the last answer.".into());
        }
    }

    /// "Something wrong?": open the log folder and run the quick health check in the
    /// background; its verdict appears in the status line.
    fn diagnose(&mut self) {
        match emily_core::paths::log_dir() {
            Ok(dir) => crate::platform::open_detached(&dir, false),
            Err(e) => tracing::warn!("no log folder: {e}"),
        }
        self.notice("Checking\u{2026}".into());
        let tx = self.tx.clone();
        let cfg = self.cfg.clone();
        let known = self
            .view
            .as_ref()
            .map(|v| v.model.known_problems())
            .unwrap_or_default();
        let name = self.cfg.agent.display_name().to_owned();
        let runtime = self.runtime.clone();
        let spawned = std::thread::Builder::new()
            .name("quick-check".into())
            .spawn(move || {
                let checks = crate::cli::doctor::quick_checks(&cfg);
                let text = crate::cli::doctor::report(&checks, &known);
                tx.send(ShellMsg::Notice(text.clone()));
                // Also as a notification: the menu is closed by now. The notifier spawns on the
                // runtime, so enter it from this plain thread.
                let _guard = runtime.enter();
                // The notification carries only the main problem (it is cut at a few hundred
                // letters); the menu line has all of it.
                let short =
                    crate::ui::truncate_chars(&crate::cli::doctor::headline(&checks, &known), 200);
                (crate::orchestrator::notify::system())(&name, &short);
            });
        if let Err(e) = spawned {
            tracing::warn!("could not start the health check: {e}");
        }
    }

    /// Refresh the "Today: ..." menu line from the usage log, off the main thread.
    fn refresh_usage(&mut self, now: Instant) {
        if let Some(at) = self.usage_read_at
            && now.duration_since(at) < USAGE_EVERY
        {
            // One more read when the throttle ends, so the line is not left stale.
            self.usage_due = Some(at + USAGE_EVERY);
            return;
        }
        self.usage_due = None;
        self.usage_read_at = Some(now);
        let Ok(path) = emily_core::usage::default_path() else {
            return;
        };
        let tx = self.tx.clone();
        let spawned = std::thread::Builder::new()
            .name("usage-read".into())
            .spawn(move || {
                let summary = crate::usage_view::load(&path, chrono::Local::now());
                tx.send(ShellMsg::Usage(crate::usage_view::menu_line(
                    &summary.today,
                )));
            });
        if let Err(e) = spawned {
            tracing::debug!("could not read the usage log: {e}");
        }
    }

    /// Start spoken wake-word training (from the Settings window).
    fn train_wake(&mut self) {
        if self.ready {
            self.inputs.send(Input::TrainWake);
        } else {
            self.starting_notice();
        }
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
        self.overlay.set_name(new_cfg.agent.display_name(), cx);
        if let Some(v) = self.view.as_mut() {
            v.set_config(&new_cfg);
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
    let shell_tx = tx.clone();
    let runtime = rt.handle().clone();
    let quit_inputs = inputs.clone();
    let quit_finished = Arc::clone(&finished);
    gpui_kit::application()
        .with_assets(crate::assets::Assets)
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
                        leave_now(0);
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
                overlay: Overlay::new(
                    cfg.assistant.overlay,
                    inputs.clone(),
                    cfg.agent.display_name().to_owned(),
                ),
                gui,
                inputs,
                config_path,
                cfg,
                ready: false,
                tx: shell_tx,
                runtime,
                usage_read_at: None,
                usage_due: None,
            };
            // First run (no key, or models missing): the Setup window opens by itself.
            shell.gui.backend().check_first_run();
            cx.spawn(async move |cx| pump(shell, rx, cx).await).detach();
        });
    // Windows returns here once the app has quit; macOS exits inside `run`.
    finished.wait(QUIT_BUDGET);
    leave_now(0)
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
                    // The overlay's system calls, outside the update.
                    shell.overlay.flush(cx);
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
        shell.overlay.flush(cx);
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
