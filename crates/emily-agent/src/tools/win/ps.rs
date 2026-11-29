//! Run a constant PowerShell script: the Windows counterpart of [`super::super::mac::osa`].
//!
//! The script text is always a constant written in this crate. Values from the model or the
//! user are passed as environment variables named `EMILY_*` (read in the script as
//! `$env:EMILY_X`), never pasted into the script, so they cannot change what it does.
//!
//! The script is handed to Windows PowerShell 5.1 (on every Windows 10/11) as `-EncodedCommand`:
//! base64 of UTF-16LE text, which survives any quoting and line breaks. It is our own constant,
//! so encoding hides nothing (the `run_command` policy refuses `-EncodedCommand` in commands the
//! model writes; that is a different path).
//!
//! Output is UTF-8. A script reports failure by throwing (`$ErrorActionPreference = 'Stop'`);
//! the error text becomes the tool error.

use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;

use crate::error::AgentError;

/// Default limit on one script.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);

/// Bytes of output kept (a script's answer is short; this only guards against runaways).
const MAX_OUTPUT_BYTES: usize = 512 * 1024;

/// Characters of an error shown to the model.
const MAX_ERROR_CHARS: usize = 600;

/// Do not flash a console window.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Put before every script: UTF-8 output without a byte-order mark, no progress bars, stop at
/// the first error.
const PREAMBLE: &str = "try { [Console]::OutputEncoding = New-Object System.Text.UTF8Encoding($false); \
    $OutputEncoding = [Console]::OutputEncoding } catch {}\n\
    $ProgressPreference = 'SilentlyContinue'\n\
    $ErrorActionPreference = 'Stop'\n";

/// Windows PowerShell 5.1 under `%SystemRoot%` (`C:\Windows` when unset).
pub fn powershell_exe() -> std::path::PathBuf {
    let root = std::env::var_os("SystemRoot")
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| "C:\\Windows".into());
    std::path::Path::new(&root)
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe")
}

/// Run `script` with `env` (names must start with `EMILY_`) and return its trimmed standard
/// output. Times out after `timeout` (the whole process tree is stopped).
pub async fn run(
    script: &'static str,
    env: &[(&str, &str)],
    timeout: Duration,
) -> Result<String, AgentError> {
    use tokio::process::Command;

    let mut cmd = Command::new(powershell_exe());
    cmd.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-OutputFormat",
        "Text",
        "-EncodedCommand",
    ])
    .arg(encode_command(script))
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true)
    .creation_flags(CREATE_NO_WINDOW);
    for (name, value) in env {
        debug_assert!(name.starts_with("EMILY_"), "script variables are EMILY_*");
        cmd.env(name, value);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| AgentError::tool(format!("could not start PowerShell: {e}")))?;
    let pid = child.id();
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let work = async {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let read_out = async {
            if let Some(s) = stdout.as_mut() {
                let _ = s.take(MAX_OUTPUT_BYTES as u64).read_to_end(&mut out).await;
            }
        };
        let read_err = async {
            if let Some(s) = stderr.as_mut() {
                let _ = s.take(MAX_OUTPUT_BYTES as u64).read_to_end(&mut err).await;
            }
        };
        tokio::join!(read_out, read_err);
        let status = child.wait().await;
        (status, out, err)
    };
    let (status, out, err) = match tokio::time::timeout(timeout, work).await {
        Ok(r) => r,
        Err(_) => {
            crate::tools::coding_agent::kill_process_tree(pid);
            return Err(AgentError::tool(format!(
                "Windows did not answer within {} s",
                timeout.as_secs()
            )));
        }
    };
    let status = status.map_err(|e| AgentError::tool(format!("PowerShell failed: {e}")))?;
    let out = decode(&out);
    if status.success() {
        return Ok(out.trim().to_owned());
    }
    let err = decode(&err);
    let msg = clean_error(if err.trim().is_empty() { &out } else { &err });
    Err(AgentError::tool(if msg.is_empty() {
        format!("PowerShell failed ({status})")
    } else {
        msg
    }))
}

/// UTF-8 text without a leading byte-order mark.
fn decode(bytes: &[u8]) -> String {
    let s = String::from_utf8_lossy(bytes);
    s.strip_prefix('\u{feff}').unwrap_or(&s).to_owned()
}

/// The first useful line(s) of a PowerShell error record, shortened. PowerShell adds position
/// and category lines (`At line:3 char:1`, `+ CategoryInfo ...`) that mean nothing to the model.
pub(crate) fn clean_error(text: &str) -> String {
    let kept: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| {
            !l.is_empty()
                && !l.starts_with("At line:")
                && !l.starts_with("At ")
                && !l.starts_with('+')
                && !l.starts_with("~")
                && !l.starts_with("#< CLIXML")
        })
        .collect();
    let joined = kept.join(" ");
    let mut s: String = joined.chars().take(MAX_ERROR_CHARS).collect();
    if joined.chars().count() > MAX_ERROR_CHARS {
        s.push('…');
    }
    s
}

/// `-EncodedCommand` text: base64 of the UTF-16LE preamble + script.
pub(crate) fn encode_command(script: &str) -> String {
    let text = format!("{PREAMBLE}{script}");
    let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64(&bytes)
}

/// Standard base64 with padding.
fn base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Check that a constant script parses (no PowerShell syntax errors), for the tests of every
/// tool that has scripts. Returns the parser's error messages.
#[cfg(test)]
pub(crate) async fn parse_errors(script: &'static str) -> Vec<String> {
    const CHECK: &str = r#"
$errs = $null
$null = [System.Management.Automation.Language.Parser]::ParseInput($env:EMILY_SCRIPT, [ref]$null, [ref]$errs)
foreach ($e in $errs) { Write-Output $e.Message }
"#;
    match run(CHECK, &[("EMILY_SCRIPT", script)], Duration::from_secs(60)).await {
        Ok(out) => out.lines().map(str::to_owned).collect(),
        Err(e) => vec![format!("could not run the parser: {e}")],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_known_values() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn errors_lose_powershell_noise() {
        let raw = "Cannot find path 'C:\\x' because it does not exist.\r\n\
                   At line:3 char:1\r\n+ Get-Item C:\\x\r\n+ ~~~~~~~~~~~~~\r\n    \
                   + CategoryInfo          : ObjectNotFound\r\n";
        assert_eq!(
            clean_error(raw),
            "Cannot find path 'C:\\x' because it does not exist."
        );
    }

    #[tokio::test]
    async fn runs_a_script_with_arguments_as_data() {
        // The value is printed back, never run: `$(...)` and quotes stay text.
        let tricky = "a'b\"c $(Write-Output pwned); d";
        let out = run(
            "Write-Output $env:EMILY_X",
            &[("EMILY_X", tricky)],
            DEFAULT_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(out, tricky);
    }

    #[tokio::test]
    async fn unicode_round_trips() {
        let out = run(
            "Write-Output \"$env:EMILY_X!\"",
            &[("EMILY_X", "Xin chào Emily")],
            DEFAULT_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(out, "Xin chào Emily!");
    }

    #[tokio::test]
    async fn a_throw_becomes_the_error() {
        let e = run("throw 'no such app'", &[], DEFAULT_TIMEOUT)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("no such app"), "{e}");
    }

    #[tokio::test]
    async fn the_parser_check_finds_syntax_errors() {
        assert!(parse_errors("Write-Output 1").await.is_empty());
        assert!(!parse_errors("if ($x { }").await.is_empty());
    }
}
