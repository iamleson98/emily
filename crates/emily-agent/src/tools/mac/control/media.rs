//! `media`: play, pause, skip and search in Music (or Spotify when only Spotify is running).

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::apps::visible_running_apps;
use super::enum_field;
use crate::error::AgentError;
use crate::tools::mac::osa::{self, Lang};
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

/// Music.app. Arguments: action, query. Output: "ok", "stopped", "none" or tab-separated fields.
pub(super) const MUSIC_SCRIPT: &str = r#"on run argv
	set act to item 1 of argv
	set q to item 2 of argv
	tell application "Music"
		if act is "play" then
			play
			return "ok"
		else if act is "pause" then
			pause
			return "ok"
		else if act is "toggle" then
			playpause
			return "ok"
		else if act is "next" then
			next track
			return "ok"
		else if act is "previous" then
			previous track
			return "ok"
		else if act is "now_playing" then
			if player state is stopped then return "stopped"
			set t to current track
			return (name of t) & tab & (artist of t) & tab & (album of t) & tab & ((player position as integer) as text) & tab & ((duration of t as integer) as text)
		else if act is "play_search" then
			set found to (every track of library playlist 1 whose name contains q)
			if (count of found) > 0 then
				set t to item 1 of found
				play t
				return "track" & tab & (name of t) & tab & (artist of t)
			end if
			set found to (every playlist whose name contains q)
			if (count of found) > 0 then
				set p to item 1 of found
				play p
				return "playlist" & tab & (name of p) & tab & ""
			end if
			set found to (every track of library playlist 1 whose artist contains q)
			if (count of found) > 0 then
				set t to item 1 of found
				play t
				return "artist" & tab & (artist of t) & tab & (name of t)
			end if
			set found to (every track of library playlist 1 whose album contains q)
			if (count of found) > 0 then
				set t to item 1 of found
				play t
				return "album" & tab & (album of t) & tab & (artist of t)
			end if
			return "none"
		end if
	end tell
	error "unknown action"
end run"#;

/// Spotify (scripted dynamically, so it need not be installed). Argument: action.
pub(super) const SPOTIFY_SCRIPT: &str = r#"function run(argv) {
  const s = Application('Spotify');
  switch (argv[0]) {
    case 'play': s.play(); return 'ok';
    case 'pause': s.pause(); return 'ok';
    case 'toggle': s.playpause(); return 'ok';
    case 'next': s.nextTrack(); return 'ok';
    case 'previous': s.previousTrack(); return 'ok';
    case 'now_playing': {
      if (s.playerState() === 'stopped') return 'stopped';
      const t = s.currentTrack;
      return [t.name(), t.artist(), t.album(), Math.round(s.playerPosition()),
              Math.round(t.duration() / 1000)].join('\t');
    }
  }
  throw new Error('unknown action');
}"#;

/// Which app plays the music.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Player {
    Music,
    Spotify,
}

/// Spotify only when it runs and Music does not; otherwise Music.
pub(crate) fn choose_player(running: &[String]) -> (Player, bool) {
    let has = |n: &str| running.iter().any(|r| r.eq_ignore_ascii_case(n));
    let (music, spotify) = (has("Music"), has("Spotify"));
    if spotify && !music {
        (Player::Spotify, true)
    } else {
        (Player::Music, music)
    }
}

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
    let mut s = format!("\"{}\" by {}", f[0], f[1]);
    if !f[2].trim().is_empty() {
        s.push_str(&format!(", from the album {}", f[2]));
    }
    s.push_str(&format!(". At {} of {}.", clock(pos), clock(dur)));
    s
}

/// Turn a `play_search` reply into a sentence.
pub(crate) fn format_search(raw: &str, query: &str) -> String {
    let f: Vec<&str> = raw.split('\t').collect();
    match f.as_slice() {
        ["none"] | [""] => format!(
            "Nothing in the Music library matches \"{query}\". (Only the library is searched, not \
             Apple Music's catalog.)"
        ),
        ["track", name, artist] => format!("Playing \"{name}\" by {artist}."),
        ["playlist", name, _] => format!("Playing the playlist {name}."),
        ["artist", artist, track] => format!("Playing {artist}, starting with \"{track}\"."),
        ["album", album, artist] => format!("Playing the album {album} by {artist}."),
        _ => raw.trim().to_owned(),
    }
}

/// The `media` tool.
pub struct Media;

#[async_trait]
impl Tool for Media {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "media".into(),
            description: "Control music playback on the user's Mac (Music app, or Spotify if only \
                          Spotify is running): play, pause, toggle, next, previous, now_playing \
                          (current track, artist, album, position), or play_search with a \
                          `query` (searches the user's Music library by track, playlist, artist \
                          or album and plays the best match; it does not search Apple Music's \
                          streaming catalog)."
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
        let query = opt_str_field(&input, "query").unwrap_or("");
        if action == "play_search" && query.is_empty() {
            return Err(AgentError::tool("play_search needs a `query`"));
        }
        let running = visible_running_apps().await.unwrap_or_default();
        let (player, is_running) = choose_player(&running);
        if !is_running && !matches!(action.as_str(), "play" | "play_search") {
            return Ok("Nothing is playing (no music app is running).".into());
        }
        let raw = match player {
            Player::Spotify => {
                if action == "play_search" {
                    return Err(AgentError::tool(
                        "searching is only supported for the Music app; Spotify is the running \
                         player. Ask the user to open Music or pick something in Spotify.",
                    ));
                }
                osa::run(
                    Lang::JavaScript,
                    SPOTIFY_SCRIPT,
                    &[&action],
                    osa::DEFAULT_TIMEOUT,
                )
                .await?
            }
            Player::Music => {
                osa::run(
                    Lang::AppleScript,
                    MUSIC_SCRIPT,
                    &[&action, query],
                    osa::DEFAULT_TIMEOUT,
                )
                .await?
            }
        };
        Ok(match action.as_str() {
            "now_playing" => format_now_playing(&raw),
            "play_search" => format_search(&raw, query),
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

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn picks_player() {
        assert_eq!(
            choose_player(&names(&["Finder", "Spotify"])),
            (Player::Spotify, true)
        );
        assert_eq!(
            choose_player(&names(&["Music", "Spotify"])),
            (Player::Music, true)
        );
        assert_eq!(choose_player(&names(&["Finder"])), (Player::Music, false));
    }

    #[test]
    fn formats_now_playing() {
        assert_eq!(format_now_playing("stopped"), "Nothing is playing.");
        assert_eq!(
            format_now_playing("Song\tBand\tRecord\t83\t225"),
            "\"Song\" by Band, from the album Record. At 1:23 of 3:45."
        );
    }

    #[test]
    fn formats_search() {
        assert!(format_search("none", "xyz").contains("Nothing in the Music library"));
        assert_eq!(
            format_search("track\tSong\tBand", "s"),
            "Playing \"Song\" by Band."
        );
        assert_eq!(
            format_search("playlist\tRoad\t", "r"),
            "Playing the playlist Road."
        );
    }

    #[test]
    fn flags() {
        assert!(!Media.sensitive());
        assert!(!Media.untrusted());
        assert!(!Media.sensitive_for(&json!({"action": "play"})));
    }

    #[tokio::test]
    async fn validates_arguments() {
        let ctx = crate::testutil::test_ctx(std::path::Path::new("/tmp"));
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
