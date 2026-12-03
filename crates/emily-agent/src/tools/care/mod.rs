//! Computer care (the `computer` pack): `disk_usage`, `cleanup`, `download` and `uninstall_app`.
//!
//! macOS only for now. TODO(windows): the same four tools for Windows (Storage Sense folders,
//! the Recycle Bin, `winget`); until then they are not offered there.
//!
//! The rules shared by all four:
//! - What can be touched is fixed in code: constant paths under the home folder, canonicalised,
//!   never through a link that leads out of it, never with `sudo`. The model only picks ids
//!   and names; it never gives a path to delete.
//! - Anything that deletes or downloads is *staged* with [`ToolContext::stage_always`]: the
//!   question is built by code from sizes measured now, the user's own yes runs it, and the
//!   place is checked again after the yes (a path that changed since the question is refused).
//!   A context that cannot ask (a sub-agent) cannot clean, download or uninstall at all.
//! - Programs (`brew`, `docker`, `xcrun`, `plutil`, `osascript`, ...) run through a [`Runner`]
//!   with a time limit, so tests never touch the real ones.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::Tool;
use super::ToolContext;
use super::file_ops::{FileOps, TrashFn};
use super::project::ProjectState;
use super::undo::UndoJournal;
use crate::error::AgentError;
use crate::jobs::JobRegistry;

pub mod cleanup;
pub mod disk_usage;
pub mod download;
pub mod files;
pub mod projects;
pub mod report;
pub mod runner;
pub mod uninstall;
pub mod walk;

pub use runner::{Output, Runner, SystemRunner};

/// Emily's own bundle identifier (`scripts/bundle.sh`): she never uninstalls or cleans herself.
pub const EMILY_BUNDLE_ID: &str = "dev.emily.agent";

/// How long a `disk_usage` answer is reused.
pub const USAGE_CACHE: Duration = Duration::from_secs(10 * 60);

/// Free and total bytes of the volume that holds a path.
pub(crate) type SpaceFn = Arc<dyn Fn(&Path) -> Option<(u64, u64)> + Send + Sync>;

/// A program that is running: its bundle identifier (may be empty) and name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningApp {
    /// `com.tinyspeck.slackmacgap`, or empty when the process has none.
    pub id: String,
    /// `Slack`.
    pub name: String,
}

/// What the four tools share.
pub struct Care {
    /// The canonical home folder.
    pub(crate) home: PathBuf,
    runner: Arc<dyn Runner>,
    trash: TrashFn,
    journal: Arc<UndoJournal>,
    /// Folders that hold apps: `/Applications` and `~/Applications`.
    pub(crate) app_dirs: Vec<PathBuf>,
    /// Homebrew's Caskroom folders (Apple silicon, Intel).
    pub(crate) caskrooms: Vec<PathBuf>,
    space: SpaceFn,
    pub(crate) jobs: JobRegistry,
    usage: Mutex<HashMap<String, (Instant, String)>>,
    /// The project folder chosen with `set_project`, searched for old build folders.
    project: ProjectState,
    /// The time now (a test moves it forward to make files look old).
    clock: Arc<dyn Fn() -> std::time::SystemTime + Send + Sync>,
}

impl Care {
    /// The real environment, sharing the Trash and the undo journal of the file tools.
    pub fn system(ops: &FileOps, jobs: JobRegistry) -> Arc<Self> {
        let home = ops.env().home().to_path_buf();
        Arc::new(Self {
            app_dirs: vec![PathBuf::from("/Applications"), home.join("Applications")],
            caskrooms: vec![
                PathBuf::from("/opt/homebrew/Caskroom"),
                PathBuf::from("/usr/local/Caskroom"),
            ],
            home,
            runner: Arc::new(SystemRunner),
            trash: Arc::clone(ops.trash()),
            journal: Arc::clone(ops.journal()),
            space: Arc::new(real_space),
            jobs,
            usage: Mutex::new(HashMap::new()),
            project: ops.project().clone(),
            clock: Arc::new(std::time::SystemTime::now),
        })
    }

    /// Run `program` (found by name) with `args`; an error when it is not installed.
    pub(crate) async fn exec(
        &self,
        program: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Result<Output, AgentError> {
        let path = self
            .runner
            .find(program)
            .ok_or_else(|| AgentError::tool(format!("{program} is not installed")))?;
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        self.runner.run(&path, &args, timeout).await
    }

    /// The time now.
    pub(crate) fn now(&self) -> std::time::SystemTime {
        (self.clock)()
    }

    /// Whether a program is installed.
    pub(crate) fn has(&self, program: &str) -> bool {
        self.runner.find(program).is_some()
    }

    /// Move a path to the Trash; says where it went when that is known.
    pub(crate) async fn trash(
        &self,
        path: &Path,
    ) -> Result<Option<super::undo::TrashPlace>, AgentError> {
        (self.trash)(path.to_path_buf()).await
    }

    pub(crate) fn journal(&self) -> &UndoJournal {
        &self.journal
    }

    /// Free and total bytes of the volume holding `path`.
    pub(crate) fn space(&self, path: &Path) -> Option<(u64, u64)> {
        (self.space)(path)
    }

    /// `~/Library/Caches` for `Library/Caches`: a path as the user would say it.
    pub(crate) fn show(&self, path: &Path) -> String {
        match path.strip_prefix(&self.home) {
            Ok(rel) if rel.as_os_str().is_empty() => "~".into(),
            Ok(rel) => format!("~/{}", rel.to_string_lossy()),
            Err(_) => path.to_string_lossy().into_owned(),
        }
    }

    /// The answer cached for `key`, when it is younger than [`USAGE_CACHE`].
    pub(crate) fn cached_usage(&self, key: &str) -> Option<String> {
        let cache = self.usage.lock().unwrap_or_else(PoisonError::into_inner);
        cache
            .get(key)
            .filter(|(at, _)| at.elapsed() < USAGE_CACHE)
            .map(|(_, text)| text.clone())
    }

    pub(crate) fn cache_usage(&self, key: String, text: String) {
        let mut cache = self.usage.lock().unwrap_or_else(PoisonError::into_inner);
        cache.insert(key, (Instant::now(), text));
    }

    /// Forget cached sizes (something was cleaned or removed).
    pub(crate) fn forget(&self) {
        self.usage
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// The programs that run right now. An error when that cannot be found out: callers then
    /// leave out whatever depends on it.
    pub(crate) async fn running_apps(&self) -> Result<Vec<RunningApp>, AgentError> {
        const SCRIPT: &str = "var p = Application('System Events').applicationProcesses(); \
            p.map(function (a) { return (a.bundleIdentifier() || '') + '\\t' + a.name(); }).join('\\n')";
        let out = self
            .exec(
                "osascript",
                &["-l", "JavaScript", "-e", SCRIPT],
                Duration::from_secs(15),
            )
            .await
            .map_err(|_| AgentError::tool("I could not check which apps are running"))?;
        if !out.ok {
            return Err(AgentError::tool("I could not check which apps are running"));
        }
        Ok(parse_running(&out.stdout))
    }
}

impl Care {
    /// What Spotlight knows: for each path, the dates of each attribute in `attrs`
    /// (`kMDItemLastUsedDate`, `kMDItemDateAdded`). `None` where Spotlight has no value or could
    /// not be asked.
    pub(crate) async fn spotlight_dates(
        &self,
        paths: &[PathBuf],
        attrs: &[&str],
    ) -> Vec<Vec<Option<chrono::DateTime<chrono::Utc>>>> {
        let mut all = Vec::with_capacity(paths.len());
        for chunk in paths.chunks(40) {
            let names: Vec<String> = chunk
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            let mut args: Vec<&str> = Vec::new();
            for attr in attrs {
                args.extend(["-name", attr]);
            }
            args.push("-raw");
            args.extend(names.iter().map(String::as_str));
            let values = match self.exec("mdls", &args, Duration::from_secs(20)).await {
                Ok(out) if out.ok => {
                    let mut parts: Vec<&str> = out.stdout.split('\0').collect();
                    // A closing NUL leaves one empty piece at the end.
                    if parts.last().is_some_and(|l| l.trim().is_empty()) {
                        parts.pop();
                    }
                    (parts.len() == chunk.len() * attrs.len())
                        .then(|| parts.into_iter().map(parse_mdls_date).collect::<Vec<_>>())
                }
                _ => None,
            };
            for i in 0..chunk.len() {
                all.push(match &values {
                    Some(v) => v[i * attrs.len()..(i + 1) * attrs.len()].to_vec(),
                    None => vec![None; attrs.len()],
                });
            }
        }
        all
    }
}

/// `2025-03-04 10:00:00 +0000`, or `(null)`.
fn parse_mdls_date(text: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_str(text.trim(), "%Y-%m-%d %H:%M:%S %z")
        .ok()
        .map(|d| d.with_timezone(&chrono::Utc))
}

/// The lines of the running-apps script: `bundle id`, a tab, `name`.
fn parse_running(text: &str) -> Vec<RunningApp> {
    text.lines()
        .filter_map(|line| {
            let (id, name) = line.split_once('\t')?;
            Some(RunningApp {
                id: id.trim().to_owned(),
                name: name.trim().to_owned(),
            })
        })
        .collect()
}

/// Fail when this context cannot ask the user (a sub-agent): nothing here may start, not even
/// the slow measuring that comes first.
pub(crate) fn require_confirmation(ctx: &ToolContext) -> Result<(), AgentError> {
    if ctx.confirm.is_some() {
        Ok(())
    } else {
        Err(AgentError::tool(
            "this action needs the user's confirmation, which is not possible here; do not try it",
        ))
    }
}

/// Free and total bytes of the volume that holds `path`: on APFS the Data volume stands for
/// everything under `/Users`.
fn real_space(path: &Path) -> Option<(u64, u64)> {
    let disks = sysinfo::Disks::new_with_refreshed_list();
    let data = disks
        .list()
        .iter()
        .find(|d| d.mount_point() == Path::new("/System/Volumes/Data"));
    let best = disks
        .list()
        .iter()
        .filter(|d| path.starts_with(d.mount_point()))
        .max_by_key(|d| d.mount_point().as_os_str().len());
    let disk = match (best, data) {
        (Some(b), Some(d)) if b.mount_point() == Path::new("/") => d,
        (Some(b), _) => b,
        (None, Some(d)) => d,
        (None, None) => return None,
    };
    Some((disk.available_space(), disk.total_space()))
}

/// The four tools of the `computer` pack.
pub(crate) fn care_tools(ops: &FileOps, jobs: JobRegistry) -> Vec<Arc<dyn Tool>> {
    let care = Care::system(ops, jobs);
    vec![
        Arc::new(disk_usage::DiskUsage::new(Arc::clone(&care))),
        Arc::new(cleanup::Cleanup::new(Arc::clone(&care))),
        Arc::new(download::Download::new(Arc::clone(&care))),
        Arc::new(uninstall::UninstallApp::new(care)),
    ]
}

/// "3 folders", "1 item".
pub(crate) fn count_of(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The first `max` characters of `text` on whole lines, so a limit never cuts a line in half.
pub(crate) fn fit_lines(text: &str, max: usize) -> String {
    let mut out = String::new();
    for line in text.lines() {
        let extra = line.chars().count() + usize::from(!out.is_empty());
        if out.chars().count() + extra > max {
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
    }
    out
}

/// A size in the form homebrew and docker print: `1.2GB`, `312.5MB`, `4kB`, `0B`.
pub(crate) fn parse_tool_size(text: &str) -> Option<u64> {
    let text = text.trim().trim_end_matches('.');
    let at = text.find(|c: char| c.is_ascii_alphabetic())?;
    let number: f64 = text[..at].trim().parse().ok()?;
    let unit = match text[at..].trim().to_ascii_lowercase().as_str() {
        "b" => 1.0,
        "kb" => 1e3,
        "mb" => 1e6,
        "gb" => 1e9,
        "tb" => 1e12,
        "kib" => 1024.0,
        "mib" => 1024.0 * 1024.0,
        "gib" => 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    (number >= 0.0).then_some((number * unit) as u64)
}

#[cfg(test)]
pub(super) mod testkit {
    //! A fake home folder, fake Trash and fake programs for the tests of all four tools.

    use std::sync::atomic::{AtomicU64, Ordering};

    use async_trait::async_trait;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::confirm::{ConfirmRegistry, Resolution};
    use crate::testutil::{TempDir, test_ctx};

    /// What a fake program does to the disk when a command line starts with the text.
    type Effect = (String, Box<dyn Fn() + Send + Sync>);

    /// Programs that are "installed", and what they print.
    pub(crate) struct FakeRunner {
        installed: Vec<&'static str>,
        replies: Mutex<Vec<(String, Output)>>,
        effects: Mutex<Vec<Effect>>,
        pub calls: Mutex<Vec<String>>,
    }

    impl FakeRunner {
        pub(crate) fn new(installed: &[&'static str]) -> Arc<Self> {
            Arc::new(Self {
                installed: installed.to_vec(),
                replies: Mutex::new(Vec::new()),
                effects: Mutex::new(Vec::new()),
                calls: Mutex::new(Vec::new()),
            })
        }

        /// A command line starting with `prefix` (`brew cleanup -n`) answers with `stdout`.
        pub(crate) fn reply(&self, prefix: &str, ok: bool, stdout: &str) {
            self.replies.lock().unwrap().push((
                prefix.to_owned(),
                Output {
                    ok,
                    stdout: stdout.to_owned(),
                    stderr: String::new(),
                },
            ));
        }

        /// Do something (a program changing the disk) whenever a command line starts with
        /// `prefix`.
        pub(crate) fn effect(&self, prefix: &str, what: impl Fn() + Send + Sync + 'static) {
            self.effects
                .lock()
                .unwrap()
                .push((prefix.to_owned(), Box::new(what)));
        }

        /// Forget every reply, to change what the programs say.
        pub(crate) fn replies_clear(&self) {
            self.replies.lock().unwrap().clear();
        }

        pub(crate) fn called(&self, prefix: &str) -> bool {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .any(|c| c.starts_with(prefix))
        }
    }

    #[async_trait]
    impl Runner for FakeRunner {
        fn find(&self, program: &str) -> Option<PathBuf> {
            self.installed
                .contains(&program)
                .then(|| Path::new("/fake/bin").join(program))
        }

        async fn run(
            &self,
            program: &Path,
            args: &[String],
            _timeout: Duration,
        ) -> Result<Output, AgentError> {
            let name = program.file_name().unwrap().to_string_lossy().into_owned();
            let line = format!("{name} {}", args.join(" "));
            self.calls.lock().unwrap().push(line.clone());
            for (prefix, what) in self.effects.lock().unwrap().iter() {
                if line.starts_with(prefix.as_str()) {
                    what();
                }
            }
            let replies = self.replies.lock().unwrap();
            replies
                .iter()
                .find(|(prefix, _)| line.starts_with(prefix.as_str()))
                .map(|(_, out)| out.clone())
                .ok_or_else(|| AgentError::tool(format!("no fake reply for: {line}")))
        }
    }

    pub(crate) struct Fx {
        pub _tmp: TempDir,
        /// The canonical folder everything lives in.
        pub root: PathBuf,
        pub home: PathBuf,
        pub care: Arc<Care>,
        pub runner: Arc<FakeRunner>,
        /// What the fake Trash was asked to take.
        pub trashed: Arc<Mutex<Vec<PathBuf>>>,
        pub reg: Arc<ConfirmRegistry>,
        pub free: Arc<AtomicU64>,
        /// Paths the fake Trash refuses (as macOS refuses what needs a password).
        pub refuse_trash: Arc<Mutex<Vec<PathBuf>>>,
        /// Seconds the clock of `care` runs ahead of the real time.
        pub skew: Arc<AtomicU64>,
    }

    impl Fx {
        /// Make every file look `days` older: the clock of `care` runs ahead. (A file's change
        /// time cannot be set, so tests cannot age files by editing their times alone.)
        pub(crate) fn skew_days(&self, days: u64) {
            self.skew.store(days * 24 * 3600, Ordering::Relaxed);
        }

        /// Set a file's modified and accessed times to `days` before the clock of `care`.
        pub(crate) fn touched(&self, path: &Path, days: u64) {
            let t = self.care.now() - Duration::from_secs(days * 24 * 3600);
            std::fs::File::open(path)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(t).set_accessed(t))
                .unwrap();
        }

        /// [`Fx::touched`] for a folder and everything in it.
        pub(crate) fn touched_tree(&self, dir: &Path, days: u64) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                if entry.path().is_dir() {
                    self.touched_tree(&entry.path(), days);
                } else {
                    self.touched(&entry.path(), days);
                }
            }
            self.touched(dir, days);
        }
    }

    /// A fake home with the folders computer care looks at, the programs `installed`, and a fake
    /// Trash that moves things into `<root>/FakeTrash`.
    pub(crate) fn fixture(installed: &[&'static str]) -> Fx {
        let tmp = TempDir::new("care");
        let root = tmp.path().canonicalize().unwrap();
        let home = root.join("home");
        for d in [
            "Library/Caches",
            "Library/Logs",
            "Library/Application Support",
            "Downloads",
            ".Trash",
            "Applications",
        ] {
            std::fs::create_dir_all(home.join(d)).unwrap();
        }
        std::fs::create_dir_all(root.join("Applications")).unwrap();
        std::fs::create_dir_all(root.join("Caskroom")).unwrap();
        let bin = root.join("FakeTrash");
        std::fs::create_dir_all(&bin).unwrap();
        let trashed = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&trashed);
        let refuse_trash: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
        let refuse = Arc::clone(&refuse_trash);
        let trash: TrashFn = Arc::new(move |p: PathBuf| {
            let log = Arc::clone(&log);
            let bin = bin.clone();
            let refuse = Arc::clone(&refuse);
            Box::pin(async move {
                if refuse.lock().unwrap().contains(&p) {
                    return Err(AgentError::tool("you do not have permission"));
                }
                let n = log.lock().unwrap().len();
                log.lock().unwrap().push(p.clone());
                let to = bin.join(format!("{n}-{}", p.file_name().unwrap().to_string_lossy()));
                std::fs::rename(&p, &to)?;
                Ok(Some(crate::tools::undo::TrashPlace::Path(to)))
            })
        });
        let runner = FakeRunner::new(installed);
        let free = Arc::new(AtomicU64::new(100_000_000_000));
        let free2 = Arc::clone(&free);
        let skew = Arc::new(AtomicU64::new(0));
        let skew2 = Arc::clone(&skew);
        let care = Arc::new(Care {
            home: home.clone(),
            runner: Arc::clone(&runner) as Arc<dyn Runner>,
            trash,
            journal: Arc::new(UndoJournal::new(root.join("undo"))),
            app_dirs: vec![root.join("Applications"), home.join("Applications")],
            caskrooms: vec![root.join("Caskroom")],
            space: Arc::new(move |_| Some((free2.load(Ordering::Relaxed), 460_000_000_000))),
            jobs: JobRegistry::new(),
            usage: Mutex::new(HashMap::new()),
            project: ProjectState::default(),
            clock: Arc::new(move || {
                std::time::SystemTime::now() + Duration::from_secs(skew2.load(Ordering::Relaxed))
            }),
        });
        Fx {
            _tmp: tmp,
            root,
            home,
            care,
            runner,
            trashed,
            reg: Arc::new(ConfirmRegistry::new()),
            free,
            refuse_trash,
            skew,
        }
    }

    /// A tool context in user turn `turn` that can ask the user.
    pub(crate) fn ctx(fx: &Fx, turn: u64) -> ToolContext {
        let mut c = test_ctx(&fx.home);
        c.user_turn = turn;
        c.confirm = Some(Arc::clone(&fx.reg));
        c
    }

    /// A context that cannot ask the user (a sub-agent).
    pub(crate) fn sub_agent_ctx(fx: &Fx) -> ToolContext {
        let mut c = test_ctx(&fx.home);
        c.confirm = None;
        c
    }

    /// The user says `said` in turn `turn`, having heard the whole question.
    pub(crate) async fn say(fx: &Fx, turn: u64, said: &str) -> Resolution {
        fx.reg.hear_question();
        fx.reg
            .resolve(turn, said, None, 0.6, &CancellationToken::new())
            .await
    }

    /// Write `bytes` zero bytes into `path`, making folders as needed.
    pub(crate) fn file(path: &Path, bytes: usize) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![7u8; bytes]).unwrap();
    }

    pub(crate) fn staged(out: &str) -> bool {
        out.starts_with("Staged for the user's confirmation:")
    }

    /// The question the user would hear.
    pub(crate) fn question(fx: &Fx) -> String {
        fx.reg.question().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_sizes_are_read() {
        assert_eq!(parse_tool_size("1.2GB"), Some(1_200_000_000));
        assert_eq!(parse_tool_size("312.5MB"), Some(312_500_000));
        assert_eq!(parse_tool_size("4kB."), Some(4_000));
        assert_eq!(parse_tool_size("0B"), Some(0));
        assert_eq!(parse_tool_size("lots"), None);
    }

    #[test]
    fn running_apps_are_parsed_by_line() {
        let got = parse_running("com.a.b\tAlpha\n\tNoId\nbroken line\n");
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].id, "com.a.b");
        assert_eq!(got[1].id, "");
        assert_eq!(got[1].name, "NoId");
    }

    #[test]
    fn lines_are_never_cut_in_half() {
        assert_eq!(fit_lines("aaa\nbbb\nccc", 8), "aaa\nbbb");
        assert_eq!(fit_lines("aaa\nbbb\nccc", 100), "aaa\nbbb\nccc");
    }
}
