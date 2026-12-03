//! Running the few programs computer care needs (`brew`, `docker`, `xcrun`, `plutil`, `mdls`,
//! `xattr`, `osascript`; on Windows `docker`, `pnpm`, `scoop`, `explorer.exe`, `msiexec` and an
//! app's own uninstaller). Always by full path, never through a shell, never with `sudo` (and
//! never asking Windows for administrator rights). Tests put a fake in its place, so nothing real
//! is ever run or cleaned.
//!
//! Windows: a `.cmd` shim (`pnpm.cmd`, `scoop.cmd`) cannot be started without `cmd.exe`, so it is
//! started as `cmd.exe /d /s /c ""<shim>" <args>"`, with constant arguments only: plain words
//! that `cmd.exe` gives no meaning to, and a path without `%` or `"`.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;

use crate::error::AgentError;

/// Most bytes of a program's output kept.
const MAX_OUTPUT_BYTES: usize = 256 * 1024;

/// Folders a program is looked for in, in order. The PATH variable is not trusted: an app has
/// a different one than a terminal.
#[cfg(not(windows))]
const PROGRAM_DIRS: [&str; 7] = [
    "/opt/homebrew/bin",
    "/usr/local/bin",
    "/usr/bin",
    "/bin",
    "/usr/sbin",
    "/sbin",
    "/Applications/Docker.app/Contents/Resources/bin",
];

/// The words of an error that means Windows wants administrator rights (error 740), which
/// Emily never asks for.
#[cfg(windows)]
pub(crate) const NEEDS_ADMIN: &str = "Windows says this needs administrator rights";

/// What a finished program printed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    /// Exit status 0.
    pub ok: bool,
    /// Standard output.
    pub stdout: String,
    /// Standard error.
    pub stderr: String,
}

/// Finds and runs programs.
#[async_trait]
pub trait Runner: Send + Sync {
    /// The full path of an installed program, or `None` when it is not installed.
    fn find(&self, program: &str) -> Option<PathBuf>;

    /// Run it with a time limit. An error means it could not start or took too long; a program
    /// that ran and failed is an [`Output`] with `ok: false`.
    async fn run(
        &self,
        program: &Path,
        args: &[String],
        timeout: Duration,
    ) -> Result<Output, AgentError>;

    /// Windows: run an app's own uninstaller, `program` with its argument text exactly as the
    /// app registered it (no shell; the program reads its own command line). The program is
    /// never killed: when the time is up Emily stops waiting and says so. Gives the exit code.
    #[cfg(windows)]
    async fn run_uninstaller(
        &self,
        program: &Path,
        args: &str,
        timeout: Duration,
    ) -> Result<Option<i32>, AgentError>;
}

/// The real thing.
pub struct SystemRunner;

/// The folders programs are looked for in on Windows, from the system's own variables.
#[cfg(windows)]
fn program_dirs() -> Vec<PathBuf> {
    let var = |name: &str| {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let mut dirs = Vec::new();
    if let Some(root) = var("SystemRoot") {
        dirs.push(root.join("System32"));
        dirs.push(root);
    }
    if let Some(pf) = var("ProgramFiles") {
        dirs.push(
            pf.join("Docker")
                .join("Docker")
                .join("resources")
                .join("bin"),
        );
        dirs.push(pf.join("nodejs"));
    }
    if let Some(roaming) = var("APPDATA") {
        dirs.push(roaming.join("npm"));
    }
    if let Some(local) = var("LOCALAPPDATA") {
        dirs.push(local.join("pnpm"));
    }
    if let Some(home) = var("USERPROFILE") {
        dirs.push(home.join("scoop").join("shims"));
    }
    dirs
}

/// Whether `text` may be handed to `cmd.exe` as one of a shim's arguments: a plain word.
#[cfg(any(windows, test))]
fn plain_word(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '*' | '/'))
}

/// The raw `cmd.exe` arguments that start the shim `shim` with `args`; `None` when a part could
/// mean something to `cmd.exe`.
#[cfg(any(windows, test))]
fn shim_command_line(shim: &str, args: &[String]) -> Option<String> {
    if shim.contains(['%', '"', '!', '\n', '\r']) || !args.iter().all(|a| plain_word(a)) {
        return None;
    }
    let mut line = format!("/d /s /c \"\"{shim}\"");
    for a in args {
        line.push(' ');
        line.push_str(a);
    }
    line.push('"');
    Some(line)
}

#[async_trait]
impl Runner for SystemRunner {
    #[cfg(not(windows))]
    fn find(&self, program: &str) -> Option<PathBuf> {
        PROGRAM_DIRS
            .iter()
            .map(|dir| Path::new(dir).join(program))
            .find(|p| p.metadata().is_ok_and(|m| m.is_file()))
    }

    /// `name`, `name.exe` or `name.cmd`, in the fixed folders.
    #[cfg(windows)]
    fn find(&self, program: &str) -> Option<PathBuf> {
        let names: Vec<String> = if Path::new(program).extension().is_some() {
            vec![program.to_owned()]
        } else {
            vec![format!("{program}.exe"), format!("{program}.cmd")]
        };
        program_dirs()
            .iter()
            .flat_map(|dir| names.iter().map(move |n| dir.join(n)))
            .find(|p| p.symlink_metadata().is_ok_and(|m| !m.is_dir()))
    }

    async fn run(
        &self,
        program: &Path,
        args: &[String],
        timeout: Duration,
    ) -> Result<Output, AgentError> {
        let name = program
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let mut command = command_for(program, args)?;
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // No self-update or analytics round trips from Homebrew.
            .env("HOMEBREW_NO_AUTO_UPDATE", "1")
            .env("HOMEBREW_NO_ANALYTICS", "1")
            .env("HOMEBREW_NO_INSTALL_CLEANUP", "1")
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| AgentError::tool(format!("could not start {name}: {e}")))?;
        let out = match tokio::time::timeout(timeout, child.wait_with_output()).await {
            Ok(r) => r.map_err(|e| AgentError::tool(format!("{name} failed: {e}")))?,
            // The child is killed when the future is dropped.
            Err(_) => {
                return Err(AgentError::tool(format!(
                    "{name} did not finish within {} seconds",
                    timeout.as_secs()
                )));
            }
        };
        let text = |bytes: &[u8]| {
            String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_OUTPUT_BYTES)]).into_owned()
        };
        Ok(Output {
            ok: out.status.success(),
            stdout: text(&out.stdout),
            stderr: text(&out.stderr),
        })
    }

    #[cfg(windows)]
    async fn run_uninstaller(
        &self,
        program: &Path,
        args: &str,
        timeout: Duration,
    ) -> Result<Option<i32>, AgentError> {
        /// `ERROR_ELEVATION_REQUIRED`.
        const ELEVATION_REQUIRED: i32 = 740;
        let name = program
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let mut command = tokio::process::Command::new(program);
        if !args.is_empty() {
            command.raw_arg(args);
        }
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // Never stop an uninstaller half-way.
            .kill_on_drop(false)
            .spawn()
            .map_err(|e| {
                if e.raw_os_error() == Some(ELEVATION_REQUIRED) {
                    AgentError::tool(NEEDS_ADMIN)
                } else {
                    AgentError::tool(format!("could not start {name}: {e}"))
                }
            })?;
        match tokio::time::timeout(timeout, child.wait()).await {
            Ok(status) => Ok(status
                .map_err(|e| AgentError::tool(format!("{name} failed: {e}")))?
                .code()),
            Err(_) => Err(AgentError::tool(format!(
                "{name} is still running after {} minutes; I stopped waiting for it",
                timeout.as_secs() / 60
            ))),
        }
    }
}

/// The command that starts `program` with `args`: directly, or a Windows `.cmd` shim through
/// `cmd.exe` with constant arguments only.
fn command_for(program: &Path, args: &[String]) -> Result<tokio::process::Command, AgentError> {
    #[cfg(windows)]
    if program
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("cmd"))
    {
        let line = shim_command_line(&program.to_string_lossy(), args)
            .ok_or_else(|| AgentError::tool("that program cannot be started safely from here"))?;
        let root = std::env::var_os("SystemRoot")
            .filter(|v| !v.is_empty())
            .map_or_else(|| PathBuf::from("C:\\Windows"), PathBuf::from);
        let mut command = tokio::process::Command::new(root.join("System32").join("cmd.exe"));
        command.raw_arg(line);
        return Ok(command);
    }
    let mut command = tokio::process::Command::new(program);
    command.args(args);
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shim_gets_only_plain_words_and_a_quoted_path() {
        let args = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            shim_command_line(
                "C:\\Users\\a b\\AppData\\Roaming\\npm\\pnpm.cmd",
                &args(&["store", "prune"])
            )
            .unwrap(),
            "/d /s /c \"\"C:\\Users\\a b\\AppData\\Roaming\\npm\\pnpm.cmd\" store prune\""
        );
        assert!(shim_command_line("C:\\x\\scoop.cmd", &args(&["cache", "rm", "*"])).is_some());
        for bad in ["a&b", "x|y", "%PATH%", "a b", "\"", "", "^x", "<in", ">out"] {
            assert!(
                shim_command_line("C:\\x\\pnpm.cmd", &args(&["store", bad])).is_none(),
                "{bad:?}"
            );
        }
        assert!(shim_command_line("C:\\100%\\pnpm.cmd", &args(&["store"])).is_none());
        assert!(shim_command_line("C:\\a\"b\\pnpm.cmd", &args(&["store"])).is_none());
    }
}
