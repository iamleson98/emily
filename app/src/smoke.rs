//! `emily run --smoke <seconds> --smoke-report <file>`: a check of the shell for CI.
//!
//! It starts gpui's event loop as `emily run` does, but without the assistant: no microphone,
//! no speaker, no network, no models. It makes the tray icon, registers the hotkey, opens and
//! closes the Settings window (and checks the process is still there with no window left),
//! shows the overlay and reads its window styles back, then leaves the way Emily leaves
//! ([`leave_now`](crate::shell::leave_now)) with exit status 0. Each step is written to the
//! JSON report as soon as it is done, so a crash still shows how far it got; a watchdog writes
//! `timed_out` and leaves with status 3 when the time is up.
//!
//! It refuses to start unless `EMILY_CONFIG` and `EMILY_DATA_DIR` are set, so it never reads or
//! writes the user's own settings and data. Hidden from `--help`; normal start-up is untouched.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use emily_core::AssistantState;
use futures::channel::mpsc::unbounded;
use gpui_kit::{ActivationPolicy, App, AsyncApp, QuitMode};
use serde::Serialize;

use crate::cli::Ctx;
use crate::gui::tasks::Backend;
use crate::gui::{Gui, GuiKind, GuiMsg};
use crate::orchestrator::input_channel;
use crate::overlay::{Overlay, native};
use crate::shell::{Hotkey, leave_now};
use crate::tray::{TrayModel, TrayView, parse_hotkey};
use crate::ui::UiEvent;

/// How long a window is given to appear (or go) before it is looked at.
const SETTLE: Duration = Duration::from_millis(1500);

/// One step: whether it worked and, if not, why.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Step {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Step {
    fn ok() -> Self {
        Self {
            ok: true,
            error: None,
        }
    }

    fn failed(why: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(why.into()),
        }
    }

    fn not_run() -> Self {
        Self::failed("not run")
    }
}

/// What the overlay window looked like to the system.
#[derive(Debug, Clone, Serialize, Default, PartialEq, Eq)]
pub struct OverlayReport {
    /// The overlay can be made click-through on this system.
    pub supported: bool,
    /// The window was created and shown.
    pub shown: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The extended window style, as hex (Windows only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ex_style: Option<String>,
    /// The style has everything the overlay needs, with the mouse passing through.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style_ok: Option<bool>,
    /// After catching the mouse and letting it through again, the style is right both times.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub passthrough_toggles: Option<bool>,
    pub visible: bool,
    /// The overlay took the keyboard (it must not).
    pub foreground: bool,
    /// The system's hit test at its centre finds the overlay itself (informational: with the
    /// mouse passing through, a real PC should find the window underneath).
    pub hit_at_centre: bool,
}

/// The JSON report.
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub platform: &'static str,
    /// Every step ran and the report is complete.
    pub finished: bool,
    /// The watchdog ended the run.
    pub timed_out: bool,
    pub tray: Step,
    pub hotkey: Step,
    pub settings_opened: Step,
    pub settings_closed: Step,
    /// The event loop still ran after the last window closed (`QuitMode::Explicit`).
    pub alive_after_last_window_closed: bool,
    /// Windows gpui still had after Settings closed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub windows_after_close: Option<usize>,
    pub overlay: OverlayReport,
    /// What was not checked, and why.
    pub skipped: Vec<String>,
    pub elapsed_ms: u64,
}

impl Report {
    fn new() -> Self {
        Self {
            platform: std::env::consts::OS,
            finished: false,
            timed_out: false,
            tray: Step::not_run(),
            hotkey: Step::not_run(),
            settings_opened: Step::not_run(),
            settings_closed: Step::not_run(),
            alive_after_last_window_closed: false,
            windows_after_close: None,
            overlay: OverlayReport::default(),
            skipped: Vec::new(),
            elapsed_ms: 0,
        }
    }
}

/// The report, shared with the watchdog thread, and where it goes.
#[derive(Clone)]
struct Out {
    report: Arc<Mutex<Report>>,
    path: PathBuf,
    started: Instant,
}

impl Out {
    /// Change the report and write it out at once.
    fn update(&self, change: impl FnOnce(&mut Report)) {
        let mut report = self.report.lock().unwrap_or_else(PoisonError::into_inner);
        change(&mut report);
        report.elapsed_ms = self.started.elapsed().as_millis() as u64;
        if let Err(e) = write_report(&self.path, &report) {
            eprintln!("smoke: {e:#}");
        }
    }
}

fn write_report(path: &Path, report: &Report) -> Result<()> {
    let text = serde_json::to_string_pretty(report)?;
    std::fs::write(path, text).with_context(|| format!("could not write {}", path.display()))
}

/// A variable that must point away from the user's own files.
fn required_env(name: &str) -> Result<PathBuf> {
    match std::env::var_os(name).filter(|v| !v.is_empty()) {
        Some(v) => Ok(PathBuf::from(v)),
        None => bail!(
            "--smoke needs {name} set to a scratch location (it must not use your own settings \
             and data)"
        ),
    }
}

/// Run the smoke check. Returns only on a refusal; otherwise the process leaves by itself.
pub fn run(rt: tokio::runtime::Runtime, ctx: &Ctx, seconds: u64, path: PathBuf) -> Result<()> {
    required_env("EMILY_CONFIG")?;
    let data_dir = required_env("EMILY_DATA_DIR")?;
    std::fs::create_dir_all(&data_dir)
        .with_context(|| format!("could not create {}", data_dir.display()))?;
    let cfg = ctx.load_config()?;
    let out = Out {
        report: Arc::new(Mutex::new(Report::new())),
        path,
        started: Instant::now(),
    };
    out.update(|_| {});

    // The watchdog: whatever happens on the main thread, the run ends in time.
    {
        let out = out.clone();
        std::thread::Builder::new()
            .name("smoke-watchdog".into())
            .spawn(move || {
                std::thread::sleep(Duration::from_secs(seconds));
                out.update(|r| r.timed_out = true);
                eprintln!("smoke: timed out after {seconds} s");
                leave_now(3);
            })
            .context("could not start the watchdog")?;
    }

    let (gui_tx, gui_rx) = unbounded::<GuiMsg>();
    let send: Arc<dyn Fn(GuiMsg) + Send + Sync> = Arc::new(move |msg| {
        let _ = gui_tx.unbounded_send(msg);
    });
    let gui = Gui::new(Arc::new(Backend::new(
        rt.handle().clone(),
        ctx.config_path.clone(),
        data_dir,
        send,
    )));
    let main_out = out.clone();
    gpui_kit::application()
        .with_assets(crate::assets::Assets)
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx: &mut App| {
            cx.set_activation_policy(ActivationPolicy::Accessory);
            gpui_kit::init(cx);
            cx.spawn(async move |cx| {
                steps(cx, &main_out, &cfg, gui, gui_rx).await;
                main_out.update(|r| r.finished = true);
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
    // Windows comes back here after `quit`; macOS leaves inside `run`.
    out.update(|r| r.finished = true);
    // The runtime is not dropped: that would wait for its blocking threads.
    let _keep = rt;
    leave_now(0)
}

/// Wait without blocking the event loop.
async fn pause(cx: &mut AsyncApp, how_long: Duration) {
    cx.background_executor().timer(how_long).await;
}

async fn steps(
    cx: &mut AsyncApp,
    out: &Out,
    cfg: &emily_core::Config,
    mut gui: Gui,
    mut gui_rx: futures::channel::mpsc::UnboundedReceiver<GuiMsg>,
) {
    // Inputs go nowhere: there is no assistant. The receiver is kept so sends do not fail.
    let (inputs, _receiver) = input_channel();

    // The hotkey.
    let (key, _) = parse_hotkey(&cfg.hotkey.key);
    let (hotkey, notice) = cx.update(|_| Hotkey::start(key, &inputs));
    out.update(|r| {
        r.hotkey = if hotkey.is_registered() {
            Step::ok()
        } else {
            Step::failed(notice.clone().unwrap_or_else(|| "no hotkey manager".into()))
        };
    });

    // The tray icon.
    let tray = cx.update(|_| TrayView::new(TrayModel::new(cfg, None)));
    out.update(|r| {
        r.tray = match &tray {
            Ok(_) => Step::ok(),
            Err(e) => Step::failed(format!("{e:#}")),
        };
    });

    // Settings: open it, let its background work answer, close it.
    let opened = cx.update(|cx| gui.open(GuiKind::Settings, cx));
    match opened {
        Err(e) => {
            out.update(|r| {
                r.settings_opened = Step::failed(format!("{e:#}"));
                r.settings_closed = Step::failed("never opened");
            });
        }
        Ok(()) => {
            pause(cx, SETTLE).await;
            while let Ok(msg) = gui_rx.try_recv() {
                if let GuiMsg::Event(kind, event) = msg {
                    cx.update(|cx| gui.deliver(kind, event, cx));
                }
            }
            let open = cx.update(|cx| gui.is_open(GuiKind::Settings, cx));
            out.update(|r| {
                r.settings_opened = if open {
                    Step::ok()
                } else {
                    Step::failed("the window was gone after opening")
                };
            });
            cx.update(|cx| gui.close_window(GuiKind::Settings, cx));
            pause(cx, SETTLE).await;
            let (still_open, left) =
                cx.update(|cx| (gui.is_open(GuiKind::Settings, cx), cx.windows().len()));
            // Still here: the event loop did not end with its last window.
            out.update(|r| {
                r.settings_closed = if still_open {
                    Step::failed("the window is still open")
                } else {
                    Step::ok()
                };
                r.alive_after_last_window_closed = true;
                r.windows_after_close = Some(left);
            });
        }
    }

    // The overlay.
    overlay_step(cx, out, inputs).await;

    // Keep the tray icon and the hotkey until the end.
    drop((tray, hotkey));
}

async fn overlay_step(cx: &mut AsyncApp, out: &Out, inputs: crate::orchestrator::InputSender) {
    if !native::SUPPORTED {
        out.update(|r| {
            r.skipped
                .push("overlay: no click-through window on this system".into());
        });
        return;
    }
    let mut overlay = Overlay::new(true, inputs, "Emily".into());
    cx.update(|cx| {
        overlay.handle(
            &UiEvent::State(AssistantState::Listening),
            Instant::now(),
            cx,
        );
    });
    pause(cx, SETTLE).await;
    let facts = cx.update(|cx| {
        overlay.with_window(cx, |window| {
            let shown = native::window_facts(window);
            // Catch the mouse, then let it through again, reading the style each time.
            let catching = native::set_passthrough(window, false)
                && native::window_facts(window)
                    .and_then(|f| f.ex_style)
                    .is_some_and(|s| native::overlay_style_ok(s, false));
            let through = native::set_passthrough(window, true)
                && native::window_facts(window)
                    .and_then(|f| f.ex_style)
                    .is_some_and(|s| native::overlay_style_ok(s, true));
            (shown, catching && through)
        })
    });
    let broken = overlay.is_broken();
    out.update(|r| {
        let o = &mut r.overlay;
        o.supported = true;
        match facts {
            None => {
                o.error = Some(if broken {
                    "the overlay window could not be created (see the log)".into()
                } else {
                    "no overlay window".into()
                });
            }
            Some((facts, toggles)) => {
                o.shown = true;
                if let Some(f) = facts {
                    o.ex_style = f.ex_style.map(|s| format!("{s:#010x}"));
                    o.style_ok = f.ex_style.map(|s| native::overlay_style_ok(s, true));
                    o.passthrough_toggles = f.ex_style.map(|_| toggles);
                    o.visible = f.visible;
                    o.foreground = f.foreground;
                    o.hit_at_centre = f.hit_at_centre;
                } else {
                    r.skipped.push(
                        "overlay styles: the system gives no window styles to read here".into(),
                    );
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_starts_with_nothing_passed() {
        let r = Report::new();
        assert!(!r.finished && !r.timed_out && !r.alive_after_last_window_closed);
        for step in [&r.tray, &r.hotkey, &r.settings_opened, &r.settings_closed] {
            assert!(!step.ok);
        }
        let json: serde_json::Value = serde_json::to_value(&r).expect("the report is plain JSON");
        assert_eq!(json["tray"]["error"], "not run");
        assert_eq!(json["overlay"]["shown"], false);
        assert!(json["overlay"].get("ex_style").is_none());
    }

    #[test]
    fn the_report_is_written_as_each_step_ends() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = Out {
            report: Arc::new(Mutex::new(Report::new())),
            path: dir.path().join("smoke.json"),
            started: Instant::now(),
        };
        out.update(|r| r.tray = Step::ok());
        let text = std::fs::read_to_string(&out.path).expect("written");
        let json: serde_json::Value = serde_json::from_str(&text).expect("JSON");
        assert_eq!(json["tray"]["ok"], true);
        assert!(json["tray"].get("error").is_none());
        assert_eq!(json["hotkey"]["ok"], false);
    }
}
