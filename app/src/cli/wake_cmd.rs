//! `emily wake calibrate`: teach the wake-word detector how you say the phrase.
//!
//! Records the phrase three times (prompts in the terminal), lets the detector's model decode
//! each recording, and saves the distinct spellings it heard to `assistant.wake_extra_keywords`.
//! The same flow runs from the menu bar ("Train Wake Word for My Voice…", prompts in the
//! overlay); see [`crate::calibrate`].

use std::io::{BufRead, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};

use super::{Ctx, WakeCmd};
use crate::calibrate::{self, Recorder, Step, TrainError};
use crate::instance::{self, Claim};

/// What to tell the user before it starts.
pub fn intro_text(phrase: &str) -> String {
    let shown = crate::tray::title_case(phrase);
    format!(
        "Emily will listen for you to say \u{201C}{shown}\u{201D} {} times, about {:.1} seconds each. Speak as you normally do, from where you normally sit.",
        calibrate::CLIPS,
        calibrate::CLIP_SECS
    )
}

/// What to tell the user when the menu-bar app is running: it would answer each "Hey Emily".
pub const RUNNING_WARNING: &str = "Emily is running in the menu bar and will answer each time you say the phrase. Choose Mode, Off from its menu while you train (or use its \"Train Wake Word for My Voice\u{2026}\" item instead).";

/// What to do once the lines are saved.
pub fn after_text(config_path: &Path, app_running: bool) -> String {
    let restart = if app_running {
        "Choose Reload Config in the Emily menu to start using it."
    } else {
        "It is used the next time Emily starts."
    };
    format!("Saved to {}. {restart}", config_path.display())
}

/// Is the menu-bar app running (does it hold the single-instance lock)?
fn app_is_running() -> bool {
    instance::lock_path()
        .and_then(|path| instance::claim(&path))
        .is_ok_and(|claim| matches!(claim, Claim::AlreadyRunning))
}

/// Block until the user presses Enter (off the async threads: stdin reads cannot be cancelled).
async fn wait_for_enter() -> Result<()> {
    tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line).map(|_| ())
    })
    .await
    .context("reading the terminal failed")?
    .context("could not read from the terminal")
}

/// Make sure the detector's model is on disk, downloading it when it is not.
async fn ensure_model() -> Result<std::path::PathBuf> {
    let models = emily_core::paths::models_dir()?;
    let Some(info) = emily_wake::models::find(emily_wake::models::KWS_EN) else {
        bail!("this build has no wake-word model");
    };
    let dir = emily_wake::models::resolve_dir(info.id, &models);
    if !emily_wake::models::missing_files(info, &dir).is_empty() {
        eprintln!(
            "Downloading the wake-word model ({} MB)\u{2026}",
            info.size_bytes / 1_000_000
        );
        emily_wake::models::download(info, &models, |_, _| {})
            .await
            .context("could not download the wake-word model")?;
    }
    Ok(dir)
}

/// Run `emily wake ...`.
pub async fn run(cmd: WakeCmd, ctx: &Ctx) -> Result<()> {
    match cmd {
        WakeCmd::Calibrate => calibrate(ctx).await,
    }
}

async fn calibrate(ctx: &Ctx) -> Result<()> {
    let cfg = ctx.load_config()?;
    let phrase = cfg.assistant.wake_phrase.clone();
    let model_dir = ensure_model().await?;
    let running = app_is_running();

    println!("{}", intro_text(&phrase));
    if running {
        eprintln!("{RUNNING_WARNING}");
    }
    print!("Press Enter when you are ready. ");
    let _ = std::io::stdout().flush();
    wait_for_enter().await?;

    let recorder = Recorder {
        hub: None,
        device: Some(cfg.audio.input_device.clone()).filter(|d| !d.trim().is_empty()),
    };
    let outcome = calibrate::learn(
        &phrase,
        &model_dir,
        &ctx.config_path,
        |step| match step {
            Step::Say(text) | Step::SayAgain(text) => println!("{text}"),
            Step::Learning => println!("{}", calibrate::LEARNING_TEXT),
        },
        || recorder.clip(),
    )
    .await;
    match outcome {
        Ok(lines) => {
            print!("{}", calibrate::learned_summary(&lines));
            println!("{}", after_text(&ctx.config_path, running));
            Ok(())
        }
        Err(TrainError::Cancelled) => bail!("cancelled"),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_intro_names_the_phrase_and_the_effort() {
        let text = intro_text("hey emily");
        assert!(text.contains("\u{201C}Hey Emily\u{201D}"), "{text}");
        assert!(
            text.contains("3 times") && text.contains("2.5 seconds"),
            "{text}"
        );
    }

    #[test]
    fn the_follow_up_depends_on_whether_the_app_is_running() {
        let path = Path::new("/home/me/.config/emily/config.toml");
        let running = after_text(path, true);
        assert!(running.starts_with("Saved to /home/me/.config/emily/config.toml."));
        assert!(running.contains("Reload Config"));
        assert!(after_text(path, false).contains("next time Emily starts"));
    }

    #[test]
    fn the_warning_says_how_to_avoid_being_answered() {
        assert!(RUNNING_WARNING.contains("Mode, Off"));
    }
}
