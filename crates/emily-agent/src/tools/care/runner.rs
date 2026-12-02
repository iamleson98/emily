//! Running the few programs computer care needs (`brew`, `docker`, `xcrun`, `plutil`, `mdls`,
//! `xattr`, `osascript`). Always by full path, never through a shell, never with `sudo`. Tests
//! put a fake in its place, so nothing real is ever run or cleaned.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;

use crate::error::AgentError;

/// Most bytes of a program's output kept.
const MAX_OUTPUT_BYTES: usize = 256 * 1024;

/// Folders a program is looked for in, in order. The PATH variable is not trusted: an app has
/// a different one than a terminal.
const PROGRAM_DIRS: [&str; 7] = [
    "/opt/homebrew/bin",
    "/usr/local/bin",
    "/usr/bin",
    "/bin",
    "/usr/sbin",
    "/sbin",
    "/Applications/Docker.app/Contents/Resources/bin",
];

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
}

/// The real thing.
pub struct SystemRunner;

#[async_trait]
impl Runner for SystemRunner {
    fn find(&self, program: &str) -> Option<PathBuf> {
        PROGRAM_DIRS
            .iter()
            .map(|dir| Path::new(dir).join(program))
            .find(|p| p.metadata().is_ok_and(|m| m.is_file()))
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
        let child = tokio::process::Command::new(program)
            .args(args)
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
}
