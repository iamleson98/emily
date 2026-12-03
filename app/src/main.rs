//! Emily: a voice-first local AI agent for macOS.
//!
//! This is the application crate: the command-line interface, the menu-bar shell and the voice
//! orchestrator that ties the `emily-*` library crates together.
#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

mod app_icon;
mod assets;
mod calibrate;
mod cli;
mod cpu;
mod errors;
mod eval;
mod gui;
mod hub_worker;
mod icon;
mod instance;
mod listen;
mod logging;
mod mode_store;
mod orchestrator;
mod overlay;
mod phrases;
mod platform;
mod plugins;
mod runtime;
mod shell;
mod smoke;
mod speak;
#[cfg(test)]
mod testkit;
mod text_mode;
mod tray;
mod ui;
mod usage_view;
mod util;

use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;

use cli::{Cli, Command, Ctx, RunArgs};
use logging::Sinks;

/// How long to wait for background threads (a blocked stdin read, say) when exiting.
const RUNTIME_EXIT_GRACE: Duration = Duration::from_millis(500);

/// Where each command's logs should go.
fn sinks_for(command: &Command) -> Sinks {
    match command {
        // The smoke check writes no log file (it must not touch the user's folders).
        Command::Run(args) if args.smoke.is_some() => Sinks::ConsoleOnly,
        Command::Run(args) if args.no_tray => Sinks::FileAndStderr,
        Command::Run(_) | Command::Listen => Sinks::FileAndConsole,
        Command::Chat(_)
        | Command::Ask(_)
        | Command::Say(_)
        | Command::Transcribe(_)
        | Command::Wake { .. }
        | Command::Voice { .. }
        | Command::Eval { .. }
        | Command::Setup
        | Command::Doctor => Sinks::FileQuietConsole,
        Command::Keys { .. }
        | Command::Account { .. }
        | Command::Models { .. }
        | Command::Config { .. }
        | Command::Memory { .. }
        | Command::Usage { .. }
        | Command::Plugins
        | Command::Install(_)
        | Command::IconSet { .. }
        | Command::InstallLoginItem
        | Command::UninstallLoginItem => Sinks::ConsoleOnly,
        #[cfg(feature = "preview")]
        Command::PreviewSettings { .. } => Sinks::ConsoleOnly,
    }
}

/// The tokio runtime: two workers are plenty (the heavy work runs on the blocking pool).
fn build_runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("emily-rt")
        .enable_all()
        .build()
        .context("could not start the async runtime")
}

async fn run_async(command: Command, ctx: &Ctx) -> Result<ExitCode> {
    match command {
        Command::Listen => listen::run(ctx).await?,
        Command::Chat(args) => text_mode::chat(ctx, args).await?,
        Command::Ask(args) => text_mode::ask(ctx, args).await?,
        Command::Say(args) => cli::voice_cmd::say(ctx, args).await?,
        Command::Transcribe(args) => cli::voice_cmd::transcribe(ctx, args).await?,
        Command::Setup => cli::setup::run(ctx).await?,
        Command::Account { cmd } => cli::account_cmd::run(cmd, ctx).await?,
        Command::Models { cmd } => cli::models::run(cmd, ctx).await?,
        Command::Wake { cmd } => cli::wake_cmd::run(cmd, ctx).await?,
        Command::Voice { cmd } => cli::voiceid_cmd::run(cmd, ctx).await?,
        Command::Eval { cmd } => eval::run(cmd, ctx).await?,
        Command::Doctor => {
            if !cli::doctor::run(ctx).await? {
                return Ok(ExitCode::FAILURE);
            }
        }
        // Handled before the runtime is built.
        Command::Run(_)
        | Command::Keys { .. }
        | Command::Config { .. }
        | Command::Memory { .. }
        | Command::Usage { .. }
        | Command::Plugins
        | Command::Install(_)
        | Command::IconSet { .. }
        | Command::InstallLoginItem
        | Command::UninstallLoginItem => {}
        #[cfg(feature = "preview")]
        Command::PreviewSettings { .. } => {}
    }
    Ok(ExitCode::SUCCESS)
}

fn execute(command: Command, ctx: Ctx) -> Result<ExitCode> {
    match command {
        Command::Run(RunArgs {
            smoke: Some(seconds),
            smoke_report: Some(report),
            ..
        }) => smoke::run(build_runtime()?, &ctx, seconds, report)?,
        Command::Run(args) => {
            let _only_one = match instance::claim(&instance::lock_path()?)? {
                instance::Claim::Acquired(guard) => guard,
                instance::Claim::AlreadyRunning => {
                    eprintln!("Emily is already running (look for its icon in the menu bar).");
                    return Ok(ExitCode::SUCCESS);
                }
            };
            if !args.no_tray {
                #[cfg(windows)]
                platform::hide_own_console();
            }
            // The shell's event loop must own the main thread; it exits the process itself.
            shell::run(build_runtime()?, ctx, args)?;
        }
        Command::Keys { cmd } => cli::keys::run(cmd, &ctx)?,
        Command::Config { cmd } => cli::config_cmd::run(cmd, &ctx)?,
        Command::Memory { cmd } => cli::memory_cmd::run(cmd, &ctx)?,
        Command::Usage { tools } => cli::usage_cmd::run(&ctx, tools)?,
        Command::Plugins => cli::plugins_cmd::run(&ctx)?,
        Command::Install(args) => cli::install_cmd::run(args)?,
        Command::IconSet { dir } => app_icon::write_iconset(&dir)?,
        #[cfg(feature = "preview")]
        Command::PreviewSettings { dir } => gui::preview::run(&dir)?,
        Command::InstallLoginItem => cli::login_item::install()?,
        Command::UninstallLoginItem => cli::login_item::uninstall()?,
        other => {
            let rt = build_runtime()?;
            let code = rt.block_on(run_async(other, &ctx));
            rt.shutdown_timeout(RUNTIME_EXIT_GRACE);
            return code;
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// The command line without the `-psn_...` argument that older versions of macOS add when an
/// app is opened from the Finder (it would be rejected as an unknown flag).
fn launch_args() -> Vec<std::ffi::OsString> {
    std::env::args_os()
        .filter(|a| !a.to_string_lossy().starts_with("-psn_"))
        .collect()
}

/// Migrate the folders of the old name. A copy of the old app may still be running and have
/// them open: `install` and `run` stop it first (and `run` also removes its login item so it
/// cannot come back at the next login); every other command leaves the folders alone this time
/// (`None`).
fn upgrade_from_old_name(command: &Command) -> Result<Option<Vec<emily_core::legacy::Outcome>>> {
    let stops_old = matches!(command, Command::Install(_) | Command::Run(_));
    let locks = instance::legacy_lock_paths();
    match instance::plan_upgrade(&locks, stops_old, instance::STOP_TIMEOUT, instance::sigterm)? {
        instance::Upgrade::SkipRunning => Ok(None),
        instance::Upgrade::Migrate => {
            if matches!(command, Command::Run(_))
                && let Some(home) = std::env::var_os("HOME")
                    .filter(|h| !h.is_empty())
                    .map(std::path::PathBuf::from)
                && cli::login_item::remove_legacy(&home)
            {
                eprintln!("Removed the old login item (it is now registered under the new name).");
            }
            Ok(Some(emily_core::legacy::migrate_all()))
        }
    }
}

/// Commands that may run the speech engine (whisper.cpp), which needs a newer processor. The
/// others (keys, settings, the login item, ...) work on any PC, so Emily can still be set up
/// and removed there.
fn needs_speech_engine(command: &Command) -> bool {
    !matches!(
        command,
        Command::Keys { .. }
            | Command::Account { .. }
            | Command::Models { .. }
            | Command::Config { .. }
            | Command::Memory { .. }
            | Command::Usage { .. }
            | Command::Plugins
            | Command::Install(_)
            | Command::IconSet { .. }
            | Command::InstallLoginItem
            | Command::UninstallLoginItem
            // It runs no speech; it reports a processor that is too old (cpu.rs) itself.
            | Command::Doctor
    )
}

fn main() -> ExitCode {
    let cli = Cli::parse_from(launch_args());
    let command = cli.resolved_command();
    // Before anything reads the config or opens the log: carry an old installation over, unless
    // an older copy still has its folders open.
    // The smoke check (CI) leaves an old installation alone.
    let smoke = matches!(&command, Command::Run(args) if args.smoke.is_some());
    let upgrade = if smoke {
        Ok(Some(Vec::new()))
    } else {
        upgrade_from_old_name(&command)
    };
    let (migrated, skipped) = match upgrade {
        Ok(Some(outcomes)) => (outcomes, false),
        Ok(None) => (Vec::new(), true),
        Err(e) => {
            eprintln!("error: {e:#}");
            return ExitCode::FAILURE;
        }
    };
    let _log = logging::init(cli.verbose, sinks_for(&command));
    // Before any speech code (only the log is open): a processor the speech engine cannot run
    // on would stop Emily with "illegal instruction" and no explanation (Windows; see cpu.rs).
    if needs_speech_engine(&command)
        && let Some(text) = cpu::message(&cpu::missing_here())
    {
        cpu::explain(&text);
        return ExitCode::FAILURE;
    }
    emily_core::usage::init_default();
    for outcome in &migrated {
        if let Some(msg) = outcome.message() {
            if outcome.is_warning() {
                tracing::warn!("migrating from the old name: {msg}");
            } else {
                tracing::info!("migrating from the old name: {msg}");
            }
        }
    }
    if skipped {
        eprintln!("{}", instance::OLD_STILL_RUNNING);
        tracing::warn!("{}", instance::OLD_STILL_RUNNING);
    }
    let result = Ctx::new(&cli).and_then(|ctx| execute(command, ctx));
    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_commands_that_may_listen_or_speak_need_the_newer_processor() {
        let cmd = |args: &[&str]| {
            let mut full = vec!["emily"];
            full.extend_from_slice(args);
            Cli::try_parse_from(full).expect("parse").resolved_command()
        };
        assert!(needs_speech_engine(&cmd(&[])));
        assert!(needs_speech_engine(&cmd(&["run"])));
        assert!(needs_speech_engine(&cmd(&["listen"])));
        assert!(!needs_speech_engine(&cmd(&["keys", "list"])));
        assert!(!needs_speech_engine(&cmd(&["uninstall-login-item"])));
        // The doctor must run on an old processor: it is what reports it.
        assert!(!needs_speech_engine(&cmd(&["doctor"])));
    }

    #[test]
    fn commands_map_to_sensible_log_sinks() {
        let run = Cli::try_parse_from(["emily", "run", "--no-tray"])
            .expect("parse")
            .resolved_command();
        assert_eq!(sinks_for(&run), Sinks::FileAndStderr);
        let chat = Cli::try_parse_from(["emily", "chat"])
            .expect("parse")
            .resolved_command();
        assert_eq!(sinks_for(&chat), Sinks::FileQuietConsole);
        let keys = Cli::try_parse_from(["emily", "keys", "list"])
            .expect("parse")
            .resolved_command();
        assert_eq!(sinks_for(&keys), Sinks::ConsoleOnly);
        let smoke =
            Cli::try_parse_from(["emily", "run", "--smoke", "30", "--smoke-report", "r.json"])
                .expect("parse")
                .resolved_command();
        assert_eq!(sinks_for(&smoke), Sinks::ConsoleOnly);
        assert!(
            Cli::try_parse_from(["emily", "run", "--smoke", "30"]).is_err(),
            "the smoke check needs a report file"
        );
        let default = Cli::try_parse_from(["emily"])
            .expect("parse")
            .resolved_command();
        assert_eq!(sinks_for(&default), Sinks::FileAndConsole);
    }
}
