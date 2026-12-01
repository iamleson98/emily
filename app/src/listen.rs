//! `emily listen`: terminal voice mode. Enter toggles recording; the transcript and the
//! streamed reply are printed. The main way to test voice without the tray.

use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::Result;
use emily_core::AssistantState;

use crate::cli::Ctx;
use crate::orchestrator::{Input, InputSender, Orchestrator, input_channel, spawn_signal_handler};
use crate::runtime::{Needs, Runtime};
use crate::ui::{UiEvent, UiSink};

/// What a line typed in the terminal asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineCommand {
    /// Start or stop recording.
    Toggle,
    /// Quit.
    Quit,
    /// Abort the current activity.
    Cancel,
    /// Reload the config.
    Reload,
    /// Not understood.
    Unknown,
}

/// Interpret a line typed in listen mode. An empty line (just Enter) toggles recording.
pub fn parse_line(line: &str) -> LineCommand {
    match line.trim().to_ascii_lowercase().as_str() {
        "" => LineCommand::Toggle,
        "q" | "quit" | "exit" => LineCommand::Quit,
        "c" | "cancel" => LineCommand::Cancel,
        "r" | "reload" => LineCommand::Reload,
        _ => LineCommand::Unknown,
    }
}

/// The line printed for a transcript.
pub fn format_transcript(text: &str, confidence: f32, language: Option<&str>) -> String {
    format!(
        "You: {text}  ({:.0}% sure, {})",
        (confidence * 100.0).clamp(0.0, 100.0),
        language.unwrap_or("?")
    )
}

/// Prints orchestrator events to the terminal.
#[derive(Default)]
struct TerminalUi {
    reply_open: Mutex<bool>,
    /// The tool last announced, so that showing "Using weather" again after its spoken hint
    /// finished playing does not print the line twice.
    announced_tool: Mutex<Option<String>>,
}

impl TerminalUi {
    fn close_reply(&self) {
        let mut open = self
            .reply_open
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *open {
            println!();
            *open = false;
        }
    }
}

impl UiSink for TerminalUi {
    fn emit(&self, event: UiEvent) {
        match event {
            UiEvent::Ready => eprintln!(
                "Ready. Press Enter to start talking, Enter again to stop. (q quits, c cancels)"
            ),
            UiEvent::State(state) => {
                self.close_reply();
                let mut announced = self
                    .announced_tool
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                match state {
                    AssistantState::Listening => {
                        *announced = None;
                        eprintln!("[listening... press Enter to stop]");
                    }
                    AssistantState::Transcribing => eprintln!("[transcribing...]"),
                    AssistantState::Thinking { tool: Some(tool) } => {
                        if announced.as_deref() != Some(tool.as_str()) {
                            eprintln!("[using {tool}...]");
                            *announced = Some(tool);
                        }
                    }
                    AssistantState::Error(e) => eprintln!("[error: {e}]"),
                    AssistantState::Idle | AssistantState::Thinking { tool: None } => {
                        *announced = None;
                    }
                    AssistantState::Speaking => {}
                }
            }
            UiEvent::Transcript {
                text,
                confidence,
                language,
            } => {
                self.close_reply();
                println!(
                    "{}",
                    format_transcript(&text, confidence, language.as_deref())
                );
            }
            UiEvent::AssistantDelta(delta) => {
                let mut open = self
                    .reply_open
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let mut out = std::io::stdout().lock();
                if !*open {
                    let _ = out.write_all(b"Emily: ");
                    *open = true;
                }
                let _ = out.write_all(delta.as_bytes());
                let _ = out.flush();
            }
            UiEvent::LastExchange { .. } => self.close_reply(),
            UiEvent::Notice(text) => {
                self.close_reply();
                eprintln!("{text}");
            }
            UiEvent::Quit => self.close_reply(),
            // Wake word, follow-up window and overlay are for the menu-bar app.
            UiEvent::FollowUp
            | UiEvent::Mode(_)
            | UiEvent::Wake(_)
            | UiEvent::WakeAck
            | UiEvent::Level(_)
            | UiEvent::Prompt(_)
            | UiEvent::Progress(_)
            | UiEvent::Task(_)
            | UiEvent::Card(_)
            | UiEvent::Reply(_) => {}
        }
    }
}

/// Read terminal lines on a dedicated thread (stdin reads cannot be cancelled) and turn them
/// into inputs. End of input shuts down.
fn spawn_line_reader(inputs: InputSender) {
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            let sent = match parse_line(&line) {
                LineCommand::Toggle => inputs.send(Input::Toggle),
                LineCommand::Quit => inputs.send(Input::Shutdown),
                LineCommand::Cancel => inputs.send(Input::Cancel),
                LineCommand::Reload => inputs.send(Input::ReloadConfig),
                LineCommand::Unknown => {
                    eprintln!(
                        "Press Enter to talk, `c` to cancel, `r` to reload the config, `q` to quit."
                    );
                    true
                }
            };
            if !sent {
                return;
            }
        }
        inputs.send(Input::Shutdown);
    });
}

/// Run terminal voice mode until quit.
pub async fn run(ctx: &Ctx) -> Result<()> {
    // The same lock as `emily run`: two processes must never both open the microphone and the
    // timer file.
    let _only_one = match crate::instance::claim(&crate::instance::lock_path()?)? {
        crate::instance::Claim::Acquired(guard) => guard,
        crate::instance::Claim::AlreadyRunning => anyhow::bail!(
            "Emily is already running (look for its icon in the menu bar); quit it before using `emily listen`."
        ),
    };
    let cfg = Arc::new(ctx.load_config()?);
    let rt = Runtime::build(cfg, Needs::VOICE).await?;
    let (inputs, receiver) = input_channel();
    let orchestrator = Orchestrator::new(
        rt,
        Arc::new(TerminalUi::default()),
        receiver,
        ctx.config_path.clone(),
        Needs::VOICE,
    )
    .terminal();
    spawn_signal_handler(inputs.clone());
    spawn_line_reader(inputs);
    orchestrator.run().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_commands() {
        assert_eq!(parse_line(""), LineCommand::Toggle);
        assert_eq!(parse_line("  \n"), LineCommand::Toggle);
        assert_eq!(parse_line("q"), LineCommand::Quit);
        assert_eq!(parse_line("Quit"), LineCommand::Quit);
        assert_eq!(parse_line("c"), LineCommand::Cancel);
        assert_eq!(parse_line("reload"), LineCommand::Reload);
        assert_eq!(parse_line("hello"), LineCommand::Unknown);
    }

    #[test]
    fn transcript_line() {
        assert_eq!(
            format_transcript("what is the weather", 0.934, Some("en")),
            "You: what is the weather  (93% sure, en)"
        );
        assert_eq!(format_transcript("x", 2.0, None), "You: x  (100% sure, ?)");
    }
}
