//! `media`: play, pause, skip and now playing for whatever plays music or video, through the
//! Windows system media session (the same one the volume flyout and media keys use: Spotify,
//! browsers, Media Player and more). Searching: opens a Spotify search when Spotify is installed.

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::enum_field;
use crate::error::AgentError;
use crate::tools::win::ps;
use crate::tools::{Tool, ToolContext, opt_str_field};

const ACTIONS: &[&str] = &[
    "play",
    "pause",
    "toggle",
    "next",
    "previous",
    "now_playing",
    "play_search",
];
const MAX_QUERY_CHARS: usize = 200;

/// Argument `EMILY_ACTION`. Output: "none" (no player has a media session), "rejected" (the
/// player refused), "ok", "stopped", or tab-separated now-playing fields
/// (title, artist, album, position seconds, length seconds).
pub(super) const SCRIPT: &str = concat!(
    r##"$null = [Windows.Media.Control.GlobalSystemMediaTransportControlsSessionManager,Windows.Media.Control,ContentType=WindowsRuntime]
$null = [Windows.Media.Control.GlobalSystemMediaTransportControlsSessionMediaProperties,Windows.Media.Control,ContentType=WindowsRuntime]
"##,
    ps_await!(),
    r##"$manager = Await ([Windows.Media.Control.GlobalSystemMediaTransportControlsSessionManager]::RequestAsync()) ([Windows.Media.Control.GlobalSystemMediaTransportControlsSessionManager])
$session = $manager.GetCurrentSession()
function Clean([string]$s) { ($s -replace '[\t\r\n]', ' ').Trim() }
if ($null -eq $session) {
  'none'
} else {
  switch ($env:EMILY_ACTION) {
    'play' { $done = Await ($session.TryPlayAsync()) ([bool]) }
    'pause' { $done = Await ($session.TryPauseAsync()) ([bool]) }
    'toggle' { $done = Await ($session.TryTogglePlayPauseAsync()) ([bool]) }
    'next' { $done = Await ($session.TrySkipNextAsync()) ([bool]) }
    'previous' { $done = Await ($session.TrySkipPreviousAsync()) ([bool]) }
    'now_playing' { $done = $null }
    default { throw 'unknown action' }
  }
  if ($env:EMILY_ACTION -ne 'now_playing') {
    if ($done) { 'ok' } else { 'rejected' }
  } else {
    $status = [string]$session.GetPlaybackInfo().PlaybackStatus
    if ($status -eq 'Closed' -or $status -eq 'Stopped') {
      'stopped'
    } else {
      $props = Await ($session.TryGetMediaPropertiesAsync()) ([Windows.Media.Control.GlobalSystemMediaTransportControlsSessionMediaProperties])
      $line = $session.GetTimelineProperties()
      $pos = $line.Position.TotalSeconds - $line.StartTime.TotalSeconds
      if ($status -eq 'Playing') { $pos += ([DateTimeOffset]::Now - $line.LastUpdatedTime).TotalSeconds }
      $len = $line.EndTime.TotalSeconds - $line.StartTime.TotalSeconds
      if ($len -lt 0) { $len = 0 }
      if ($pos -gt $len) { $pos = $len }
      if ($pos -lt 0) { $pos = 0 }
      (Clean $props.Title) + "`t" + (Clean $props.Artist) + "`t" + (Clean $props.AlbumTitle) + "`t" + [int]$pos + "`t" + [int]$len
    }
  }
}
"##
);

/// Argument `EMILY_URI`: a `spotify:search:...` link built by this crate. Output: "ok", or
/// "no spotify" when Spotify is not installed (so Windows never shows an "open with" dialog).
pub(super) const SEARCH_SCRIPT: &str = r##"if ($env:EMILY_URI -notmatch '^spotify:search:[A-Za-z0-9%._~-]*$') { throw 'not a Spotify search link' }
$installed = (Test-Path 'Registry::HKEY_CLASSES_ROOT\spotify') -or [bool](Get-StartApps | Where-Object { $_.Name -like 'Spotify*' })
if (-not $installed) {
  'no spotify'
} else {
  Start-Process -FilePath $env:EMILY_URI
  'ok'
}
"##;

fn clock(secs: i64) -> String {
    let secs = secs.max(0);
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// Turn a `now_playing` reply into a sentence.
pub(crate) fn format_now_playing(raw: &str) -> String {
    if raw.trim() == "stopped" || raw.trim().is_empty() {
        return "Nothing is playing.".into();
    }
    let f: Vec<&str> = raw.split('\t').collect();
    if f.len() < 5 {
        return raw.trim().to_owned();
    }
    let pos = f[3].trim().parse().unwrap_or(0);
    let dur = f[4].trim().parse().unwrap_or(0);
    let mut s = if f[1].trim().is_empty() {
        format!("\"{}\"", f[0])
    } else {
        format!("\"{}\" by {}", f[0], f[1])
    };
    if !f[2].trim().is_empty() {
        s.push_str(&format!(", from the album {}", f[2]));
    }
    if dur > 0 {
        s.push_str(&format!(". At {} of {}.", clock(pos), clock(dur)));
    } else {
        s.push('.');
    }
    s
}

/// The Spotify link that opens a search, or an error for a query that cannot be used. The text
/// is URL-encoded, so nothing in it can change the link.
pub(crate) fn spotify_search_uri(query: &str) -> Result<String, AgentError> {
    let q = query.trim();
    if q.is_empty() {
        return Err(AgentError::tool("play_search needs a `query`"));
    }
    if q.chars().count() > MAX_QUERY_CHARS || q.chars().any(char::is_control) {
        return Err(AgentError::tool("that search is not valid"));
    }
    Ok(format!("spotify:search:{}", urlencoding::encode(q)))
}

/// The `media` tool.
pub struct Media;

#[async_trait]
impl Tool for Media {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "media".into(),
            description: "Control music playback on the user's computer (whatever player is \
                          active: Spotify, a browser, Media Player): play, pause, toggle, next, \
                          previous, now_playing (current track, artist, album, position), or \
                          play_search with a `query` (opens a search in Spotify if it is \
                          installed; it cannot start playing a song by itself)."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ACTIONS},
                    "query": {"type": "string", "description": "What to play, for play_search."}
                },
                "required": ["action"],
                "additionalProperties": false
            }),
        }
    }

    fn spoken_hint(&self, input: &Value) -> Option<String> {
        match input.get("action").and_then(Value::as_str) {
            Some("play_search") => Some("Looking for that in your music.".into()),
            _ => None,
        }
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        let action = enum_field(&input, "action", ACTIONS)?;
        if action == "play_search" {
            let query = opt_str_field(&input, "query").unwrap_or("");
            let uri = spotify_search_uri(query)?;
            let out = ps::run(SEARCH_SCRIPT, &[("EMILY_URI", &uri)], ps::DEFAULT_TIMEOUT).await?;
            return if out == "ok" {
                Ok(format!(
                    "Opened a search for \"{query}\" in Spotify. I cannot start a song from a \
                     search, so tell the user to pick a result."
                ))
            } else {
                Err(AgentError::tool(
                    "searching for music needs Spotify, and it is not installed. Ask the user to \
                     start playing something in their music app, then use play, pause, next or \
                     previous.",
                ))
            };
        }
        let raw = ps::run(SCRIPT, &[("EMILY_ACTION", &action)], ps::DEFAULT_TIMEOUT).await?;
        if raw == "none" {
            return Ok(if action == "play" {
                "No music app is open, so there is nothing to play. Ask the user to open one, \
                 for example Spotify."
                    .into()
            } else {
                "Nothing is playing (no music app is open).".into()
            });
        }
        if raw == "rejected" {
            return Err(AgentError::tool(
                "the music app did not accept that command (it may not support it)",
            ));
        }
        Ok(match action.as_str() {
            "now_playing" => format_now_playing(&raw),
            "play" => "Playing.".into(),
            "pause" => "Paused.".into(),
            "toggle" => "Toggled play/pause.".into(),
            "next" => "Skipped to the next track.".into(),
            _ => "Went back to the previous track.".into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_now_playing() {
        assert_eq!(format_now_playing("stopped"), "Nothing is playing.");
        assert_eq!(
            format_now_playing("Song\tBand\tRecord\t83\t225"),
            "\"Song\" by Band, from the album Record. At 1:23 of 3:45."
        );
        assert_eq!(format_now_playing("A video\t\t\t5\t0"), "\"A video\".");
    }

    #[test]
    fn builds_a_safe_search_link() {
        assert_eq!(
            spotify_search_uri(" Despacito & Co ").unwrap(),
            "spotify:search:Despacito%20%26%20Co"
        );
        // Whatever the text holds, the link keeps the safe character set the script checks.
        let uri = spotify_search_uri("a:b/c?d=e\"f'g;h").unwrap();
        assert!(
            uri["spotify:search:".len()..]
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "%._~-".contains(c)),
            "{uri}"
        );
        assert!(spotify_search_uri("  ").is_err());
        assert!(spotify_search_uri("a\nb").is_err());
        assert!(spotify_search_uri(&"x".repeat(201)).is_err());
    }

    #[test]
    fn flags() {
        assert!(!Media.sensitive());
        assert!(!Media.untrusted());
        assert!(!Media.sensitive_for(&json!({"action": "play"})));
    }

    #[tokio::test]
    async fn validates_arguments() {
        let ctx = crate::testutil::test_ctx(std::path::Path::new("."));
        assert!(
            Media
                .call(json!({"action": "explode"}), &ctx)
                .await
                .is_err()
        );
        assert!(
            Media
                .call(json!({"action": "play_search"}), &ctx)
                .await
                .is_err()
        );
    }
}
