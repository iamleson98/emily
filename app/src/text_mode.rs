//! `javis ask` and `javis chat`: the agent from the terminal, optionally speaking its answers
//! through the same pipeline the voice assistant uses.

use std::io::{BufRead, IsTerminal, Write};
use std::sync::Arc;

use anyhow::{Result, anyhow};
use javis_agent::TurnOutcome;
use javis_agent::agent::UserTurn;
use javis_audio::Cue;
use tokio::sync::Mutex;
use tokio::sync::mpsc::unbounded_channel;
use tokio_util::sync::CancellationToken;

use crate::cli::{AskArgs, Ctx, SpeakArgs, join_words};
use crate::errors;
use crate::orchestrator::SHUTDOWN_BUDGET;
use crate::runtime::{Needs, Runtime};
use crate::speak::{AudioOut, PlayGate, SpeechSink, TurnObserver, drive_turn};

/// Streams the reply to stdout as it arrives; tool activity goes to stderr.
struct StdoutObserver;

impl TurnObserver for StdoutObserver {
    fn text_delta(&mut self, delta: &str) {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(delta.as_bytes());
        let _ = out.flush();
    }

    fn tool_started(&mut self, name: &str) {
        eprintln!("[using {name}...]");
    }
}

async fn build_chat(ctx: &Ctx, speak: bool) -> Result<Runtime> {
    let cfg = Arc::new(ctx.load_config()?);
    Runtime::build(cfg, Needs::chat(speak)).await
}

/// Run one turn: stream to stdout, and speak when `speak` is set.
async fn run_one(
    rt: &Runtime,
    agent: &Mutex<javis_agent::Agent>,
    text: String,
    speak: bool,
    cancel: &CancellationToken,
) -> Result<()> {
    let sink = match (speak, rt.tts.clone(), rt.player.clone()) {
        (true, Some(tts), Some(player)) => {
            let gate = PlayGate::new(Arc::new(player) as Arc<dyn AudioOut>);
            Some((
                SpeechSink::start(tts, Arc::clone(&gate), cancel.clone(), || {}),
                gate,
            ))
        }
        _ => None,
    };
    let mut guard = agent.lock().await;
    let run = drive_turn(
        &mut guard,
        UserTurn::typed(text),
        sink.as_ref().map(|(s, _)| s),
        cancel,
        &mut StdoutObserver,
    )
    .await;
    drop(guard);
    println!();

    let mut outcome = Ok(());
    match run.result {
        Ok(TurnOutcome::Completed { .. }) => {}
        Ok(TurnOutcome::Cancelled { .. }) => eprintln!("(interrupted)"),
        Err(e) => {
            // The details go to the log; the person gets one friendly sentence, printed here
            // and also spoken when the answers are.
            tracing::warn!(error = %e, "the question failed");
            match errors::spoken_agent_error(&e, &rt.fast_provider_id, crate::lang::Lang::En) {
                Some(message) => {
                    if let Some((sink, gate)) = &sink {
                        gate.cue(Cue::Error);
                        sink.say(message.clone()).await;
                    }
                    outcome = Err(anyhow!(message));
                }
                None => eprintln!("(interrupted)"),
            }
        }
    }
    if let Some((sink, _)) = sink {
        sink.finish().await;
    }
    outcome
}

/// Run a turn; Ctrl-C cancels it (the answer so far is kept) instead of killing the process.
async fn run_interruptible(
    rt: &Runtime,
    agent: &Mutex<javis_agent::Agent>,
    text: String,
    speak: bool,
    cancel: &CancellationToken,
) -> Result<()> {
    let turn = run_one(rt, agent, text, speak, cancel);
    tokio::pin!(turn);
    tokio::select! {
        r = &mut turn => r,
        _ = tokio::signal::ctrl_c() => {
            cancel.cancel();
            turn.await
        }
    }
}

/// Fold the finished conversation into memory (bounded, errors logged).
async fn save_memories(rt: &Runtime, agent: &Mutex<javis_agent::Agent>) {
    let history = agent.lock().await.end_session();
    if let (Some(history), Some(consolidator)) = (history, rt.consolidator.clone()) {
        eprintln!("(saving memories...)");
        if tokio::time::timeout(SHUTDOWN_BUDGET, consolidator.run(history))
            .await
            .is_err()
        {
            tracing::warn!("saving memories timed out");
        }
    }
}

/// `javis ask`: one question, streamed answer. Builds only what it needs (no speech model, and
/// no voice or audio output unless `--speak`) and does not consolidate memories: one question
/// is not a session worth summarising, and it would cost a second and some tokens.
pub async fn ask(ctx: &Ctx, args: AskArgs) -> Result<()> {
    let cfg = Arc::new(ctx.load_config()?);
    let rt = Runtime::build(cfg, Needs::ask(args.speak)).await?;
    let agent = rt.require_agent()?;
    let cancel = CancellationToken::new();
    let text = join_words(&args.text);

    let result = run_interruptible(&rt, &agent, text, args.speak, &cancel).await;
    rt.shutdown().await;
    result
}

const CHAT_HELP: &str = "Commands: /reset forget this conversation (and save memories), /quit leave. Ctrl-C interrupts an answer.";

/// `javis chat`: a REPL over the same agent.
pub async fn chat(ctx: &Ctx, args: SpeakArgs) -> Result<()> {
    let rt = build_chat(ctx, args.speak).await?;
    if args.speak {
        // The first spoken answer should not pay for listing voices and cold caches.
        rt.spawn_warmup();
    }
    let agent = rt.require_agent()?;

    let (lines_tx, mut lines) = unbounded_channel::<String>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if lines_tx.send(line).is_err() {
                break;
            }
        }
    });

    let interactive = std::io::stdin().is_terminal();
    if interactive {
        println!(
            "Javis chat{}. {CHAT_HELP}",
            if args.speak { " (speaking)" } else { "" }
        );
    }
    loop {
        if interactive {
            print!("You: ");
            let _ = std::io::stdout().flush();
        }
        let line = tokio::select! {
            line = lines.recv() => line,
            _ = tokio::signal::ctrl_c() => {
                println!();
                None
            }
        };
        let Some(line) = line else { break };
        let line = line.trim();
        match line {
            "" => continue,
            "/quit" | "/exit" | "/q" => break,
            "/help" => {
                println!("{CHAT_HELP}");
                continue;
            }
            "/reset" => {
                save_memories(&rt, &agent).await;
                println!("(conversation reset)");
                continue;
            }
            _ => {}
        }
        if interactive {
            print!("Javis: ");
            let _ = std::io::stdout().flush();
        }
        let cancel = CancellationToken::new();
        if let Err(e) = run_interruptible(&rt, &agent, line.to_owned(), args.speak, &cancel).await {
            eprintln!("error: {e:#}");
        }
    }
    save_memories(&rt, &agent).await;
    rt.shutdown().await;
    Ok(())
}
