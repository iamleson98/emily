//! Command-line interface: argument definitions and shared command context.

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{ArgAction, Args, Parser, Subcommand};
use emily_core::Config;

pub mod account_cmd;
pub mod config_cmd;
pub mod doctor;
pub mod install_cmd;
pub mod keys;
pub mod login_item;
pub mod memory_cmd;
pub mod models;
pub mod plugins_cmd;
pub mod setup;
pub mod usage_cmd;
pub mod voice_cmd;
pub mod voiceid_cmd;
pub mod wake_cmd;

/// Emily: a voice-first local AI agent for macOS.
#[derive(Debug, Parser)]
#[command(name = "emily", version, about, long_about = None)]
pub struct Cli {
    /// Increase log detail (`-v` debug, `-vv` trace).
    #[arg(short, long, action = ArgAction::Count, global = true)]
    pub verbose: u8,

    /// Use this config file instead of `~/.config/emily/config.toml` (or `$EMILY_CONFIG`).
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// What to do. Defaults to `run`.
    #[command(subcommand)]
    pub command: Option<Command>,
}

impl Cli {
    /// The command to execute (`run` when none was given).
    pub fn resolved_command(&self) -> Command {
        self.command
            .clone()
            .unwrap_or(Command::Run(RunArgs::default()))
    }
}

/// Top-level commands.
#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    /// Run the menu-bar app with the global hotkey (default).
    Run(RunArgs),
    /// Terminal voice mode: press Enter to start and stop talking.
    Listen,
    /// Text REPL through the same agent (memory, tools).
    Chat(SpeakArgs),
    /// Ask a single question and stream the answer to stdout.
    Ask(AskArgs),
    /// Speak text with the configured voice.
    Say(SayArgs),
    /// Transcribe a WAV file and print the transcript.
    Transcribe(TranscribeArgs),
    /// Interactive first-run setup wizard.
    Setup,
    /// Check that everything works; exits with status 1 if anything fails.
    Doctor,
    /// Manage API keys in the system keychain (macOS Keychain, Windows Credential Manager).
    Keys {
        /// Subcommand.
        #[command(subcommand)]
        cmd: KeysCmd,
    },
    /// Sign in to your Microsoft account (calendar, contacts, mail drafts, reminders, notes).
    Account {
        /// Subcommand.
        #[command(subcommand)]
        cmd: AccountCmd,
    },
    /// List and download speech models.
    Models {
        /// Subcommand.
        #[command(subcommand)]
        cmd: ModelsCmd,
    },
    /// Show or edit the configuration file.
    Config {
        /// Subcommand.
        #[command(subcommand)]
        cmd: ConfigCmd,
    },
    /// Show token usage (and estimated cost, once prices are set) for today, 7 and 30 days.
    Usage {
        /// Show how many times each tool (and tool pack) was called instead of tokens.
        #[arg(long)]
        tools: bool,
    },
    /// List the plugins compiled into this build, whether they are enabled, and their tools.
    Plugins,
    /// Inspect and edit long-term memory.
    Memory {
        /// Subcommand.
        #[command(subcommand)]
        cmd: MemoryCmd,
    },
    /// Voice test set: record your own voice and measure speech recognition on it.
    Eval {
        /// Subcommand.
        #[command(subcommand)]
        cmd: EvalCmd,
    },
    /// Teach Emily your voice so she ignores other voices ("only my voice").
    Voice {
        /// Subcommand.
        #[command(subcommand)]
        cmd: VoiceCmd,
    },
    /// Wake-word tools.
    Wake {
        /// Subcommand.
        #[command(subcommand)]
        cmd: WakeCmd,
    },
    /// Install Emily (macOS: Emily.app to Applications; Windows: emily.exe to your programs folder)
    /// and start it at every login.
    Install(InstallArgs),
    /// Start Emily automatically at login (macOS LaunchAgent; Windows Run registry value).
    InstallLoginItem,
    /// Remove the login item.
    UninstallLoginItem,
    /// Write the app icon as an `.iconset` folder (used by `scripts/bundle.sh`).
    #[command(hide = true)]
    IconSet {
        /// The folder to create.
        dir: PathBuf,
    },
    /// Developer tool: draw the Settings window into PNG files, without opening a window.
    #[cfg(feature = "preview")]
    #[command(hide = true)]
    PreviewSettings {
        /// The folder to write the pictures to.
        dir: PathBuf,
    },
}

/// Arguments of `emily install`.
#[derive(Debug, Clone, Default, Args)]
pub struct InstallArgs {
    /// The app bundle to install (default: the bundle this binary runs from, else
    /// `dist/Emily.app`). On Windows: the `emily.exe` to install (default: this one).
    #[arg(long, value_name = "PATH")]
    pub bundle: Option<PathBuf>,
}

/// Arguments of `emily run`.
#[derive(Debug, Clone, Default, Args)]
pub struct RunArgs {
    /// No menu-bar icon: hotkey only, logging to stderr.
    #[arg(long)]
    pub no_tray: bool,
    /// For CI: check the shell (tray icon, hotkey, Settings, overlay) without the assistant and
    /// leave within this many seconds. Needs `EMILY_CONFIG` and `EMILY_DATA_DIR`.
    #[arg(long, hide = true, value_name = "SECONDS", requires = "smoke_report")]
    pub smoke: Option<u64>,
    /// Where `--smoke` writes its JSON report.
    #[arg(long, hide = true, value_name = "PATH", requires = "smoke")]
    pub smoke_report: Option<PathBuf>,
}

/// `--speak` flag shared by the text commands.
#[derive(Debug, Clone, Default, Args)]
pub struct SpeakArgs {
    /// Also speak the answers aloud.
    #[arg(long)]
    pub speak: bool,
}

/// Arguments of `emily ask`.
#[derive(Debug, Clone, Args)]
pub struct AskArgs {
    /// The question.
    #[arg(required = true, num_args = 1.., value_name = "TEXT")]
    pub text: Vec<String>,
    /// Also speak the answer aloud.
    #[arg(long)]
    pub speak: bool,
}

/// Arguments of `emily say`.
#[derive(Debug, Clone, Args)]
pub struct SayArgs {
    /// What to say.
    #[arg(required = true, num_args = 1.., value_name = "TEXT")]
    pub text: Vec<String>,
}

/// Arguments of `emily transcribe`.
#[derive(Debug, Clone, Args)]
pub struct TranscribeArgs {
    /// Path of a WAV file (any rate or channel count).
    pub wav: PathBuf,
}

/// `emily keys ...`
#[derive(Debug, Clone, Subcommand)]
pub enum KeysCmd {
    /// Store a key (hidden prompt, or one line from a pipe).
    Set {
        /// Secret id, e.g. `openai`, `anthropic`, `tavily`.
        id: String,
    },
    /// Show where each known key comes from (never prints values by default).
    List {
        /// Show a masked preview of each key, such as `sk-ab…wxyz`.
        #[arg(long)]
        show_masked: bool,
    },
    /// Delete a key from the Keychain.
    Remove {
        /// Secret id.
        id: String,
    },
}

/// `emily account ...`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Subcommand)]
pub enum AccountCmd {
    /// Sign in: Emily shows a web address and a code; you open the address yourself.
    Login,
    /// Show who is signed in.
    Status,
    /// Forget the saved sign-in on this computer.
    Logout,
}

/// `emily models ...`
#[derive(Debug, Clone, Subcommand)]
pub enum ModelsCmd {
    /// List the catalog with install status.
    List,
    /// Download models (default: the configured speech models).
    Download {
        /// Catalog ids; see `emily models list`.
        ids: Vec<String>,
    },
}

/// `emily config ...`
#[derive(Debug, Clone, Subcommand)]
pub enum ConfigCmd {
    /// Print the config file path.
    Path,
    /// Print the effective configuration.
    Show,
    /// Open the config in `$EDITOR` (fallback: TextEdit).
    Edit,
}

/// `emily wake ...`
#[derive(Debug, Clone, Subcommand)]
pub enum WakeCmd {
    /// Teach Emily how you say the wake phrase (records it three times).
    Calibrate,
}

/// `emily voice ...`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Subcommand)]
pub enum VoiceCmd {
    /// Teach Emily your voice: read 6 short sentences aloud (about 1 minute).
    Enroll,
    /// Say one sentence and see whether Emily would take it as your voice.
    Test,
    /// Show whether your voice is saved.
    Status,
    /// Delete your saved voice.
    Forget,
}

/// `emily eval ...`
#[derive(Debug, Clone, Subcommand)]
pub enum EvalCmd {
    /// Record yourself reading a list of prompts (resumable).
    Record(EvalRecordArgs),
    /// Transcribe the recordings and report word error rate, language, speed and end-of-turn.
    Run(EvalRunArgs),
    /// Compare two JSON reports written by `eval run --json`.
    Compare(EvalCompareArgs),
}

/// Arguments of `emily eval record`.
#[derive(Debug, Clone, Args)]
pub struct EvalRecordArgs {
    /// Name of the test set (recordings live in `<data dir>/evals/<NAME>/`).
    #[arg(long, value_name = "NAME", default_value = "default")]
    pub set: String,
    /// Extra prompts to add to the built-in list: a text file with one sentence per line and an
    /// (`#` starts a comment).
    #[arg(long, value_name = "FILE")]
    pub prompts: Option<PathBuf>,
    /// Offer every prompt again, even ones already recorded (a new take replaces the old).
    #[arg(long)]
    pub redo: bool,
}

/// Arguments of `emily eval run`.
#[derive(Debug, Clone, Args)]
pub struct EvalRunArgs {
    /// Name of the test set.
    #[arg(long, value_name = "NAME", default_value = "default")]
    pub set: String,
    /// Also write the results as JSON (default path: `<set>/results/<time>.json`).
    #[arg(long)]
    pub json: bool,
    /// Where `--json` writes the report.
    #[arg(long, value_name = "PATH", requires = "json")]
    pub out: Option<PathBuf>,
}

/// Arguments of `emily eval compare`.
#[derive(Debug, Clone, Args)]
pub struct EvalCompareArgs {
    /// The earlier report.
    pub a: PathBuf,
    /// The later report.
    pub b: PathBuf,
}

/// `emily memory ...`
#[derive(Debug, Clone, Subcommand)]
pub enum MemoryCmd {
    /// List all memories.
    List,
    /// Show one memory in full.
    Show {
        /// Memory id (see `emily memory list`).
        id: String,
    },
    /// Delete a memory.
    Forget {
        /// Memory id.
        id: String,
    },
    /// Search memories (BM25, plus embeddings when a model is loaded).
    Search {
        /// Query words.
        #[arg(required = true, num_args = 1.., value_name = "QUERY")]
        query: Vec<String>,
    },
    /// Weekly maintenance: merge duplicates, retire stale projects, prune old files and log.
    Tidy {
        /// Show what would change and write nothing (needs no API key).
        #[arg(long)]
        dry_run: bool,
        /// Merge duplicate clusters without asking a model (keeps the pinned or oldest one).
        #[arg(long)]
        no_llm: bool,
    },
    /// Reveal the memory folder in Finder.
    Open,
}

/// Facts shared by every command: where the config lives and how chatty to be.
#[derive(Debug, Clone)]
pub struct Ctx {
    /// Resolved config file path.
    pub config_path: PathBuf,
}

impl Ctx {
    /// Resolve the config path from `--config`, `$EMILY_CONFIG` or the default location.
    pub fn new(cli: &Cli) -> Result<Self> {
        let config_path = match &cli.config {
            Some(p) => p.clone(),
            None => emily_core::paths::config_file()?,
        };
        Ok(Self { config_path })
    }

    /// Load and validate the config (a missing file yields defaults).
    pub fn load_config(&self) -> Result<Config> {
        Config::load_from(&self.config_path)
            .with_context(|| format!("could not load config {}", self.config_path.display()))
    }
}

/// Join the words of a multi-word argument into one string.
pub fn join_words(words: &[String]) -> String {
    words.join(" ").trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    fn parse(args: &[&str]) -> Cli {
        let mut full = vec!["emily"];
        full.extend_from_slice(args);
        Cli::try_parse_from(full).expect("parse")
    }

    #[test]
    fn no_arguments_means_run() {
        let cli = parse(&[]);
        assert!(matches!(
            cli.resolved_command(),
            Command::Run(RunArgs {
                no_tray: false,
                smoke: None,
                ..
            })
        ));
    }

    #[test]
    fn run_no_tray() {
        let cli = parse(&["run", "--no-tray"]);
        assert!(matches!(
            cli.resolved_command(),
            Command::Run(RunArgs {
                no_tray: true,
                smoke: None,
                ..
            })
        ));
    }

    #[test]
    fn global_flags_work_anywhere() {
        let cli = parse(&[
            "-vv",
            "ask",
            "what",
            "time",
            "is",
            "it",
            "--speak",
            "--config",
            "/tmp/x.toml",
        ]);
        assert_eq!(cli.verbose, 2);
        assert_eq!(
            cli.config.as_deref(),
            Some(std::path::Path::new("/tmp/x.toml"))
        );
        match cli.resolved_command() {
            Command::Ask(a) => {
                assert!(a.speak);
                assert_eq!(join_words(&a.text), "what time is it");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn say_requires_text() {
        assert!(Cli::try_parse_from(["emily", "say"]).is_err());
        let cli = parse(&["say", "Hello", "from", "Emily"]);
        match cli.resolved_command() {
            Command::Say(a) => assert_eq!(join_words(&a.text), "Hello from Emily"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn keys_and_models_subcommands() {
        assert!(matches!(
            parse(&["keys", "list", "--show-masked"]).resolved_command(),
            Command::Keys {
                cmd: KeysCmd::List { show_masked: true }
            }
        ));
        assert!(matches!(
            parse(&["keys", "set", "openai"]).resolved_command(),
            Command::Keys {
                cmd: KeysCmd::Set { .. }
            }
        ));
        match parse(&["models", "download", "small.en", "kokoro-en"]).resolved_command() {
            Command::Models {
                cmd: ModelsCmd::Download { ids },
            } => assert_eq!(ids.len(), 2),
            other => panic!("unexpected {other:?}"),
        }
        assert!(Cli::try_parse_from(["emily", "keys", "set"]).is_err());
    }

    #[test]
    fn account_subcommands() {
        for (arg, want) in [
            ("login", AccountCmd::Login),
            ("status", AccountCmd::Status),
            ("logout", AccountCmd::Logout),
        ] {
            match parse(&["account", arg]).resolved_command() {
                Command::Account { cmd } => assert_eq!(cmd, want),
                other => panic!("unexpected {other:?}"),
            }
        }
        assert!(Cli::try_parse_from(["emily", "account"]).is_err());
    }

    #[test]
    fn memory_search_takes_several_words() {
        match parse(&["memory", "search", "favourite", "colour"]).resolved_command() {
            Command::Memory {
                cmd: MemoryCmd::Search { query },
            } => assert_eq!(query.len(), 2),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn install_and_the_hidden_icon_command_parse() {
        assert!(matches!(
            parse(&["install"]).resolved_command(),
            Command::Install(InstallArgs { bundle: None })
        ));
        match parse(&["install", "--bundle", "/tmp/Emily.app"]).resolved_command() {
            Command::Install(a) => {
                assert_eq!(
                    a.bundle.as_deref(),
                    Some(std::path::Path::new("/tmp/Emily.app"))
                );
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(matches!(
            parse(&["icon-set", "/tmp/x.iconset"]).resolved_command(),
            Command::IconSet { .. }
        ));
    }

    #[test]
    fn wake_calibrate_parses() {
        assert!(matches!(
            parse(&["wake", "calibrate"]).resolved_command(),
            Command::Wake {
                cmd: WakeCmd::Calibrate
            }
        ));
        assert!(Cli::try_parse_from(["emily", "wake"]).is_err());
        assert!(Cli::try_parse_from(["emily", "wake", "frobnicate"]).is_err());
    }

    #[test]
    fn voice_subcommands_parse() {
        for (word, cmd) in [
            ("enroll", VoiceCmd::Enroll),
            ("test", VoiceCmd::Test),
            ("status", VoiceCmd::Status),
            ("forget", VoiceCmd::Forget),
        ] {
            assert!(matches!(
                parse(&["voice", word]).resolved_command(),
                Command::Voice { cmd: c } if c == cmd
            ));
        }
        assert!(Cli::try_parse_from(["emily", "voice"]).is_err());
        assert!(Cli::try_parse_from(["emily", "voice", "frobnicate"]).is_err());
    }

    #[test]
    fn eval_subcommands_parse() {
        match parse(&["eval", "record"]).resolved_command() {
            Command::Eval {
                cmd: EvalCmd::Record(a),
            } => assert_eq!(
                (a.set.as_str(), a.prompts, a.redo),
                ("default", None, false)
            ),
            other => panic!("unexpected {other:?}"),
        }
        match parse(&[
            "eval",
            "record",
            "--set",
            "mine",
            "--prompts",
            "p.txt",
            "--redo",
        ])
        .resolved_command()
        {
            Command::Eval {
                cmd: EvalCmd::Record(a),
            } => {
                assert_eq!(a.set, "mine");
                assert_eq!(a.prompts.as_deref(), Some(std::path::Path::new("p.txt")));
                assert!(a.redo);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(matches!(
            parse(&["eval", "run", "--json", "--out", "r.json"]).resolved_command(),
            Command::Eval {
                cmd: EvalCmd::Run(EvalRunArgs {
                    json: true,
                    out: Some(_),
                    ..
                })
            }
        ));
        assert!(Cli::try_parse_from(["emily", "eval", "run", "--out", "r.json"]).is_err());
        assert!(matches!(
            parse(&["eval", "compare", "a.json", "b.json"]).resolved_command(),
            Command::Eval {
                cmd: EvalCmd::Compare(_)
            }
        ));
        assert!(Cli::try_parse_from(["emily", "eval", "compare", "a.json"]).is_err());
        assert!(Cli::try_parse_from(["emily", "eval"]).is_err());
    }

    #[test]
    fn unknown_command_is_rejected() {
        assert!(Cli::try_parse_from(["emily", "frobnicate"]).is_err());
    }
}
