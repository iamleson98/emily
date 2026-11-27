//! `emily eval record`: walk through the prompts and save a WAV plus a manifest entry for each.
//!
//! The session logic ([`run_session`]) is separated from the terminal and the microphone
//! behind the [`Studio`] trait so resume, skip, re-record and quit can be tested with a script.

use std::io::Write;
use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use emily_audio::{EndpointConfig, MicHub, STT_SAMPLE_RATE, StreamingEndpointer};

use super::manifest::{Item, Manifest};
use super::prompts::Prompt;

/// How long to wait for the first word before giving up on a recording.
const NO_SPEECH_TIMEOUT: Duration = Duration::from_secs(20);
/// How often the recording loop looks at the keyboard and the capture events.
const POLL: Duration = Duration::from_millis(30);

/// One finished recording.
#[derive(Debug, Clone, PartialEq)]
pub struct Take {
    /// Mono 16 kHz samples, untrimmed: leading silence, pauses and trailing silence included.
    pub samples: Vec<f32>,
    /// Milliseconds of speech the VAD detected; 0 means it heard nothing.
    pub speech_ms: u32,
}

/// What a session needs from the outside world.
pub trait Studio {
    /// Show a line of text to the user.
    fn show(&mut self, message: &str);
    /// Show `prompt` and read one line; `None` when the input has ended.
    fn ask(&mut self, prompt: &str) -> Result<Option<String>>;
    /// Record one take (blocking until it ends).
    fn capture(&mut self) -> Result<Take>;
}

/// How a session ended.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    /// Prompts recorded this session (a re-recorded prompt counts once).
    pub recorded: usize,
    /// Prompts skipped (they are offered again next session).
    pub skipped: usize,
    /// Prompts not reached because the user quit.
    pub remaining: usize,
    /// The user quit (or input ended) before the end of the list.
    pub quit: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Go,
    Skip,
    Quit,
    Unknown,
}

fn parse_command(line: &str) -> Command {
    match line.trim().to_lowercase().as_str() {
        "" | "r" | "record" | "next" => Command::Go,
        "s" | "skip" => Command::Skip,
        "q" | "quit" | "exit" => Command::Quit,
        _ => Command::Unknown,
    }
}

/// Offer each prompt in `queue`, saving takes into `dir` and recording them in `manifest`
/// (which is written to disk after every take, so quitting loses nothing).
pub fn run_session<S: Studio>(
    studio: &mut S,
    dir: &Path,
    manifest: &mut Manifest,
    queue: &[Prompt],
) -> Result<Summary> {
    let mut summary = Summary::default();
    for (index, prompt) in queue.iter().enumerate() {
        let mut counted = false;
        'prompt: loop {
            studio.show(&format!(
                "\n[{}/{}] ({})  \u{201C}{}\u{201D}",
                index + 1,
                queue.len(),
                prompt.lang,
                prompt.text
            ));
            let Some(line) = studio.ask("Enter = record, s = skip, q = quit > ")? else {
                return Ok(quit(summary, queue.len() - index - usize::from(counted)));
            };
            match parse_command(&line) {
                Command::Unknown => {
                    studio.show("Press Enter to record, s to skip or q to quit.");
                    continue 'prompt;
                }
                Command::Skip => {
                    summary.skipped += 1;
                    break 'prompt;
                }
                Command::Quit => {
                    return Ok(quit(summary, queue.len() - index));
                }
                Command::Go => {}
            }
            let take = studio.capture()?;
            if take.speech_ms == 0 || take.samples.is_empty() {
                studio.show("Nothing was heard. Check the microphone and try again.");
                continue 'prompt;
            }
            let item = save_take(dir, manifest, prompt, &take)?;
            if !counted {
                summary.recorded += 1;
                counted = true;
            }
            studio.show(&format!(
                "Saved {:.1} s of audio ({} ms of speech).",
                item.duration_ms as f64 / 1000.0,
                item.speech_ms
            ));
            let Some(line) = studio.ask("Enter = next, r = record again, q = quit > ")? else {
                return Ok(quit(summary, queue.len() - index - 1));
            };
            match line.trim().to_lowercase().as_str() {
                "r" | "again" => continue 'prompt,
                "q" | "quit" | "exit" => return Ok(quit(summary, queue.len() - index - 1)),
                _ => break 'prompt,
            }
        }
    }
    Ok(summary)
}

fn quit(mut summary: Summary, remaining: usize) -> Summary {
    summary.quit = true;
    summary.remaining = remaining;
    summary
}

/// Write the WAV and the manifest entry for `take`.
fn save_take(dir: &Path, manifest: &mut Manifest, prompt: &Prompt, take: &Take) -> Result<Item> {
    std::fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
    let wav = format!("{}.wav", prompt.id);
    let path = dir.join(&wav);
    emily_audio::write_wav(&path, &take.samples, STT_SAMPLE_RATE)
        .with_context(|| format!("could not write {}", path.display()))?;
    let item = Item {
        id: prompt.id.clone(),
        text: prompt.text.clone(),
        lang: prompt.lang.clone(),
        wav,
        duration_ms: (take.samples.len() as u64 * 1000) / u64::from(STT_SAMPLE_RATE),
        speech_ms: take.speech_ms,
        recorded_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    };
    manifest.upsert(item.clone());
    manifest.save(dir)?;
    Ok(item)
}

/// The real terminal and microphone.
///
/// Takes are kept **whole**: nothing is trimmed, so natural pauses inside the sentence and a
/// real stretch of silence after it survive, which is what the end-of-turn simulator needs. A
/// take ends on Enter or after [`END_SILENCE_MS`] of silence; Enter pressed early keeps
/// recording until at least [`MIN_TRAILING_MS`] of trailing silence has been captured.
pub struct Terminal {
    lines: Receiver<String>,
    hub: MicHub,
    min_speech_ms: u32,
    max_take: Duration,
}

impl Terminal {
    /// Start reading the keyboard on a background thread (stdin reads cannot be cancelled, so
    /// one thread serves the whole session). `device` is the input device (`None` = default).
    pub fn new(device: Option<String>, min_speech_ms: u32, max_take: Duration) -> Self {
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            loop {
                line.clear();
                match std::io::stdin().read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if tx.send(line.trim().to_owned()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Self {
            lines,
            hub: MicHub::new(device),
            min_speech_ms,
            max_take,
        }
    }
}

/// Silence after the last word that ends a take by itself.
pub const END_SILENCE_MS: u32 = 3000;
/// Least trailing silence kept in a take, even when Enter is pressed sooner.
pub const MIN_TRAILING_MS: u32 = 1500;

/// Should a take stop now? Pure so the stop rules can be tested.
///
/// * `enter`: the user pressed Enter.
/// * `heard`: speech has started.
/// * `ended`: the endpointer saw [`END_SILENCE_MS`] of silence after speech.
/// * `trailing_ms`: silence since the last speech.
/// * `elapsed`: time since the take began.
fn should_stop(
    enter: bool,
    heard: bool,
    ended: bool,
    trailing_ms: u32,
    elapsed: Duration,
    max_take: Duration,
) -> bool {
    if ended || elapsed >= max_take {
        return true;
    }
    if !heard {
        return enter || elapsed > NO_SPEECH_TIMEOUT;
    }
    enter && trailing_ms >= MIN_TRAILING_MS
}

impl Studio for Terminal {
    fn show(&mut self, message: &str) {
        println!("{message}");
    }

    fn ask(&mut self, prompt: &str) -> Result<Option<String>> {
        print!("{prompt}");
        std::io::stdout()
            .flush()
            .context("could not write to the terminal")?;
        Ok(self.lines.recv().ok())
    }

    fn capture(&mut self) -> Result<Take> {
        let sub = self.hub.subscribe().context(
            "could not start recording (is microphone access allowed for this terminal?)",
        )?;
        println!(
            "\u{25CF} Recording: speak now, pauses are fine. Press Enter when done (or stay quiet for {} s).",
            END_SILENCE_MS / 1000
        );
        let mut endpointer = StreamingEndpointer::new(EndpointConfig {
            end_silence_ms: END_SILENCE_MS,
            min_speech_ms: self.min_speech_ms,
            ..EndpointConfig::default()
        });
        let started = Instant::now();
        let mut samples: Vec<f32> = Vec::new();
        let mut enter = false;
        loop {
            if let Some(chunk) = sub.recv_timeout(POLL) {
                samples.extend_from_slice(&chunk.samples);
                endpointer.push(&chunk.samples);
            } else if sub.is_closed() {
                bail!("the microphone stopped delivering audio");
            }
            match self.lines.try_recv() {
                Ok(_) | Err(mpsc::TryRecvError::Disconnected) => enter = true,
                Err(mpsc::TryRecvError::Empty) => {}
            }
            if should_stop(
                enter,
                endpointer.has_speech(),
                endpointer.ended(),
                endpointer.trailing_silence_ms(),
                started.elapsed(),
                self.max_take,
            ) {
                break;
            }
        }
        let silent = self.hub.silent_input();
        drop(sub);
        if silent {
            bail!(
                "the microphone delivered only silence: allow microphone access for your terminal in System Settings, Privacy & Security, Microphone"
            );
        }
        Ok(Take {
            samples,
            speech_ms: endpointer.speech_ms(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use crate::eval::manifest::pending;

    /// Scripted answers and takes.
    struct Script {
        answers: VecDeque<Option<String>>,
        takes: VecDeque<Take>,
        shown: Vec<String>,
        asked: usize,
    }

    impl Script {
        fn new(answers: &[Option<&str>], takes: Vec<Take>) -> Self {
            Self {
                answers: answers.iter().map(|a| a.map(str::to_owned)).collect(),
                takes: takes.into(),
                shown: Vec::new(),
                asked: 0,
            }
        }
    }

    impl Studio for Script {
        fn show(&mut self, message: &str) {
            self.shown.push(message.to_owned());
        }
        fn ask(&mut self, _prompt: &str) -> Result<Option<String>> {
            self.asked += 1;
            Ok(self.answers.pop_front().flatten())
        }
        fn capture(&mut self) -> Result<Take> {
            self.takes.pop_front().context("script ran out of takes")
        }
    }

    fn take(samples: usize) -> Take {
        Take {
            samples: vec![0.1; samples],
            speech_ms: 800,
        }
    }

    fn prompts() -> Vec<Prompt> {
        vec![
            Prompt::new("one", "en"),
            Prompt::new("two", "en"),
            Prompt::new("Stop now", "en"),
        ]
    }

    #[test]
    fn records_every_prompt_and_writes_wavs_and_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = Manifest::new("t");
        let mut s = Script::new(
            &[Some(""), Some(""), Some(""), Some(""), Some(""), Some("")],
            vec![take(16_000), take(8_000), take(32_000)],
        );
        let summary = run_session(&mut s, dir.path(), &mut m, &prompts()).unwrap();
        assert_eq!(
            summary,
            Summary {
                recorded: 3,
                ..Summary::default()
            }
        );
        let on_disk = Manifest::load(dir.path(), "t").unwrap();
        assert_eq!(on_disk, m);
        assert_eq!(on_disk.items.len(), 3);
        assert_eq!(on_disk.items[0].duration_ms, 1000);
        assert_eq!(on_disk.items[2].text, "Stop now");
        let back = emily_audio::read_wav_16k_mono(&dir.path().join(&on_disk.items[1].wav)).unwrap();
        assert_eq!(back.len(), 8_000);
    }

    #[test]
    fn skipped_prompts_are_not_saved_and_come_back_next_time() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = Manifest::new("t");
        let mut s = Script::new(
            &[Some("s"), Some(""), Some(""), Some("s")],
            vec![take(1600)],
        );
        let list = prompts();
        let summary = run_session(&mut s, dir.path(), &mut m, &list).unwrap();
        assert_eq!((summary.recorded, summary.skipped), (1, 2));
        let left = pending(&list, &m, dir.path(), false);
        let texts: Vec<_> = left.iter().map(|p| p.text.as_str()).collect();
        assert_eq!(texts, ["one", "Stop now"]);
    }

    #[test]
    fn quitting_midway_keeps_what_was_recorded_and_resumes_later() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = Manifest::new("t");
        let list = prompts();
        let mut s = Script::new(&[Some(""), Some(""), Some("q")], vec![take(1600)]);
        let summary = run_session(&mut s, dir.path(), &mut m, &list).unwrap();
        assert_eq!(
            (summary.recorded, summary.remaining, summary.quit),
            (1, 2, true)
        );

        // A new session in a new process: reload the manifest and continue with what is left.
        let mut m2 = Manifest::load(dir.path(), "t").unwrap();
        let queue = pending(&list, &m2, dir.path(), false);
        assert_eq!(queue.len(), 2);
        assert_eq!(queue[0].text, "two");
        let mut s2 = Script::new(
            &[Some(""), Some(""), Some(""), Some("")],
            vec![take(1600), take(1600)],
        );
        let summary = run_session(&mut s2, dir.path(), &mut m2, &queue).unwrap();
        assert_eq!(summary.recorded, 2);
        assert!(pending(&list, &m2, dir.path(), false).is_empty());
    }

    #[test]
    fn re_recording_replaces_the_take_and_counts_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = Manifest::new("t");
        let list = vec![Prompt::new("one", "en")];
        let mut s = Script::new(
            &[Some(""), Some("r"), Some(""), Some("")],
            vec![take(16_000), take(32_000)],
        );
        let summary = run_session(&mut s, dir.path(), &mut m, &list).unwrap();
        assert_eq!(summary.recorded, 1);
        assert_eq!(m.items.len(), 1);
        assert_eq!(m.items[0].duration_ms, 2000);
    }

    #[test]
    fn a_silent_take_is_not_saved_and_asks_again() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = Manifest::new("t");
        let list = vec![Prompt::new("one", "en")];
        let silent = Take {
            samples: vec![0.0; 1600],
            speech_ms: 0,
        };
        let mut s = Script::new(&[Some(""), Some(""), Some("")], vec![silent, take(1600)]);
        let summary = run_session(&mut s, dir.path(), &mut m, &list).unwrap();
        assert_eq!(summary.recorded, 1);
        assert!(s.shown.iter().any(|l| l.contains("Nothing was heard")));
    }

    #[test]
    fn end_of_input_quits_cleanly_and_junk_input_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = Manifest::new("t");
        let mut s = Script::new(&[Some("huh?"), None], vec![]);
        let summary = run_session(&mut s, dir.path(), &mut m, &prompts()).unwrap();
        assert!(summary.quit);
        assert_eq!((summary.recorded, summary.remaining), (0, 3));
        assert!(m.items.is_empty());
    }

    #[test]
    fn stop_rules() {
        let max = Duration::from_secs(30);
        let secs = Duration::from_secs;
        // Enter before any speech ends the take (it will be reported as silent).
        assert!(should_stop(true, false, false, 0, secs(1), max));
        assert!(!should_stop(false, false, false, 0, secs(5), max));
        assert!(
            should_stop(false, false, false, 0, secs(21), max),
            "gave up waiting for speech"
        );
        // Enter right after the last word keeps recording until 1.5 s of silence.
        assert!(!should_stop(true, true, false, 400, secs(4), max));
        assert!(should_stop(true, true, false, 1500, secs(5), max));
        // Without Enter, pauses are fine until the endpointer's 3 s of silence.
        assert!(!should_stop(false, true, false, 2900, secs(8), max));
        assert!(should_stop(false, true, true, 3100, secs(9), max));
        // A hard cap.
        assert!(should_stop(false, true, false, 0, secs(30), max));
    }

    #[test]
    fn command_parsing() {
        assert_eq!(parse_command(""), Command::Go);
        assert_eq!(parse_command(" S "), Command::Skip);
        assert_eq!(parse_command("Quit"), Command::Quit);
        assert_eq!(parse_command("zzz"), Command::Unknown);
    }
}
