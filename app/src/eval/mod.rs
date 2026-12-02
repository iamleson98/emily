//! A personal voice test set: record yourself reading fixed sentences, then measure the speech
//! recogniser on those recordings.
//!
//! * `emily eval record` saves WAVs and a manifest under `<data dir>/evals/<set>/`.
//! * `emily eval run` transcribes them exactly as the live app does and reports word error
//!   rate, confidence, speed and simulated end-of-turn timing.
//! * `emily eval compare` diffs two saved runs.
//!
//! Nothing here uses the Keychain or any API key: only the local speech model is loaded.

pub mod compare;
pub mod manifest;
pub mod prompts;
pub mod record;
pub mod report;
pub mod run;
pub mod wer;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use emily_audio::{EndpointConfig, ReplayOptions};
use emily_core::Config;
use emily_memory::MemoryStore;
use emily_stt::TranscribeOptions;

use crate::cli::{Ctx, EvalCmd, EvalCompareArgs, EvalRecordArgs, EvalRunArgs};
use manifest::{Manifest, evals_dir, pending, set_dir};
use report::{Report, Settings};

/// Longest a single prompt may be recorded.
const MAX_TAKE_SECS: u64 = 30;

/// Run `emily eval ...`.
pub async fn run(cmd: EvalCmd, ctx: &Ctx) -> Result<()> {
    match cmd {
        EvalCmd::Record(args) => record_cmd(ctx, args).await,
        EvalCmd::Run(args) => run_cmd(ctx, args).await,
        EvalCmd::Compare(args) => compare_cmd(&args),
    }
}

fn target_dir(set: &str) -> Result<PathBuf> {
    set_dir(&evals_dir()?, set)
}

async fn record_cmd(ctx: &Ctx, args: EvalRecordArgs) -> Result<()> {
    let cfg = ctx.load_config()?;
    let dir = target_dir(&args.set)?;
    let mut manifest = Manifest::load(&dir, &args.set)?;

    if let Some(file) = &args.prompts {
        let text = std::fs::read_to_string(file)
            .with_context(|| format!("could not read {}", file.display()))?;
        let (custom, warnings) = prompts::parse_file(&text);
        for w in warnings {
            eprintln!("{}: {w}", file.display());
        }
        if custom.is_empty() {
            bail!("{} has no usable prompts", file.display());
        }
        manifest.add_custom(&custom);
        manifest.save(&dir)?;
    }
    let all = prompts::merge(&[&prompts::builtin(), &manifest.custom_prompts]);
    let queue = pending(&all, &manifest, &dir, args.redo);
    if queue.is_empty() {
        println!(
            "All {} prompts of set `{}` are recorded. Use `emily eval run --set {}`, or `--redo` to record them again.",
            all.len(),
            args.set,
            args.set
        );
        return Ok(());
    }
    println!(
        "Set `{}`: {} of {} prompts to record. Files go to {}",
        args.set,
        queue.len(),
        all.len(),
        dir.display()
    );
    println!(
        "Speak each sentence naturally, the way you would to Emily, pauses included. Press Enter when you are done."
    );

    let device = Some(cfg.audio.input_device.clone()).filter(|d| !d.trim().is_empty());
    let (min_speech_ms, max_take) = (
        cfg.audio.min_speech_ms,
        Duration::from_secs(u64::from(cfg.audio.max_utterance_secs).min(MAX_TAKE_SECS)),
    );
    let summary = tokio::task::spawn_blocking(move || {
        let mut terminal = record::Terminal::new(device, min_speech_ms, max_take);
        record::run_session(&mut terminal, &dir, &mut manifest, &queue)
    })
    .await
    .context("recording task failed")??;
    println!(
        "\nRecorded {}, skipped {}{}.",
        summary.recorded,
        summary.skipped,
        if summary.quit {
            format!(
                ", {} not reached (run the same command to resume)",
                summary.remaining
            )
        } else {
            String::new()
        }
    );
    Ok(())
}

/// The end-of-turn simulation settings: what the live capture builds from the config.
fn replay_options(cfg: &Config) -> ReplayOptions {
    ReplayOptions {
        endpoint: EndpointConfig {
            end_silence_ms: cfg.audio.end_silence_ms,
            min_speech_ms: cfg.audio.min_speech_ms,
            ..EndpointConfig::default()
        },
        ..ReplayOptions::default()
    }
}

/// Open memory read-only for the recogniser's glossary, as the live app does. Never fails the
/// run: a missing or unreadable memory just means no extra terms.
fn open_memory_for_vocabulary(cfg: &Config) -> Option<MemoryStore> {
    if !cfg.memory.enabled {
        return None;
    }
    let dir = crate::runtime::memory_dir().ok()?;
    if !dir.is_dir() {
        return None; // do not create the folder just to read an empty glossary
    }
    MemoryStore::open(&dir).ok()
}

async fn run_cmd(ctx: &Ctx, args: EvalRunArgs) -> Result<()> {
    let cfg = ctx.load_config()?;
    let dir = target_dir(&args.set)?;
    let manifest = Manifest::load(&dir, &args.set)?;
    if manifest.items.is_empty() {
        bail!(
            "set `{}` has no recordings yet: run `emily eval record --set {}`",
            args.set,
            args.set
        );
    }

    let models = emily_core::paths::models_dir()?;
    eprintln!("Loading the speech model...");
    let stt = crate::runtime::load_stt(&cfg, &models)
        .await
        .map_err(|p| anyhow!(p.detail))?;

    let memory = open_memory_for_vocabulary(&cfg);
    let vocabulary = crate::runtime::stt_vocabulary(&cfg, memory.as_ref());
    // Exactly the live app's options (see Orchestrator::transcribe), except that there is no
    // previous utterance: every prompt is scored on its own.
    let opts = TranscribeOptions {
        languages: cfg.stt.languages.clone(),
        vocabulary: vocabulary.clone(),
        previous_text: None,
        prefer: None,
        beam_size: cfg.stt.beam_size,
        cancel: None,
    };
    let replay = replay_options(&cfg);
    let settings = Settings {
        model: cfg.stt.model.clone(),
        languages: cfg.stt.languages.clone(),
        beam_size: cfg.stt.beam_size,
        vocabulary,
        end_silence_ms: cfg.audio.end_silence_ms,
        min_speech_ms: cfg.audio.min_speech_ms,
    };
    let created = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);

    let set = args.set.clone();
    let scored_dir = dir.clone();
    let evaluation = tokio::task::spawn_blocking(move || {
        run::evaluate(
            stt.as_ref(),
            &scored_dir,
            &manifest,
            &opts,
            &replay,
            &mut |done, total, r| eprintln!("[{done}/{total}] {:.0}%  {}", r.wer * 100.0, r.text),
        )
    })
    .await
    .context("evaluation task failed")?;
    for id in &evaluation.missing {
        eprintln!("warning: the recording for {id} is missing; skipped");
    }
    let report = Report::new(&set, created, settings, evaluation.items);

    println!("{}", report::format_report(&report));
    if args.json {
        let path = match args.out {
            Some(p) => p,
            None => dir.join("results").join(format!(
                "{}.json",
                chrono::Local::now().format("%Y%m%d-%H%M%S")
            )),
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
        }
        let json = serde_json::to_string_pretty(&report).context("could not encode the report")?;
        std::fs::write(&path, json)
            .with_context(|| format!("could not write {}", path.display()))?;
        eprintln!("Wrote {}", path.display());
    }
    Ok(())
}

fn compare_cmd(args: &EvalCompareArgs) -> Result<()> {
    let a = compare::load(&args.a)?;
    let b = compare::load(&args.b)?;
    print!("{}", compare::format_comparison(&a, &b));
    Ok(())
}
