//! Reassurance while a long tool runs.
//!
//! A slow tool call (a long command, a big download) can leave the user hearing nothing. After a
//! tool has been running for [`QUIET_FOR`], Javis says something ("Still working on it.", or the
//! latest progress report from the tool, in the user's language), then once more after
//! [`SECOND_AFTER`], and after that every [`REPEAT_EVERY`] so a long call is not chatty.
//!
//! `deep_work` is not one of those calls any more: it runs in the background and returns at
//! once, and its progress goes to the menu-bar status line, never to speech.

use std::time::{Duration, Instant};

use crate::lang::Lang;

/// A tool must have run this long before the first reassurance.
pub const QUIET_FOR: Duration = Duration::from_secs(20);
/// Time between the first and the second reassurance.
pub const SECOND_AFTER: Duration = Duration::from_secs(60);
/// Time between reassurances after the second.
pub const REPEAT_EVERY: Duration = Duration::from_secs(120);

/// How long to stay quiet, and how often to speak after that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pacing {
    /// A tool must have run this long before the first reassurance.
    pub quiet_for: Duration,
    /// Minimum time from the first reassurance to the second.
    pub second_after: Duration,
    /// Minimum time between later reassurances.
    pub repeat_every: Duration,
}

impl Default for Pacing {
    fn default() -> Self {
        Self {
            quiet_for: QUIET_FOR,
            second_after: SECOND_AFTER,
            repeat_every: REPEAT_EVERY,
        }
    }
}

/// Should Javis say that it is still working now? `tool_since` is when the running tool started
/// (none when no tool is running); `last_said` is when the previous reassurance was spoken this
/// turn and `said` how many have been spoken so far.
pub fn reassurance_due(
    pacing: Pacing,
    tool_since: Option<Instant>,
    last_said: Option<Instant>,
    said: u32,
    now: Instant,
) -> bool {
    let Some(since) = tool_since else {
        return false;
    };
    if now.saturating_duration_since(since) < pacing.quiet_for {
        return false;
    }
    let gap = if said <= 1 {
        pacing.second_after
    } else {
        pacing.repeat_every
    };
    last_said.is_none_or(|spoken| now.saturating_duration_since(spoken) >= gap)
}

/// Longest progress report that is spoken.
const MAX_SPOKEN_CHARS: usize = 120;

/// A tool's progress report ("Wrote src/parser.py") as a short sentence for speech, in the
/// user's language: paths shrink to their file name, a dot inside a name is spoken ("parser dot
/// py"), markup and underscores go, and the sentence says it is the state so far. `None` when
/// nothing speakable is left.
pub fn spoken_progress(lang: Lang, message: &str) -> Option<String> {
    let dot = match lang {
        Lang::Vi => " chấm ",
        Lang::En => " dot ",
    };
    let words: Vec<String> = message
        .split_whitespace()
        .map(|word| {
            // Paths: only the last component is worth hearing.
            let word = word.trim_end_matches('/');
            let word = word.rsplit('/').next().unwrap_or(word);
            let word: String = word
                .chars()
                .filter(|c| !c.is_control() && !matches!(c, '*' | '`' | '#' | '"' | '<' | '>'))
                .map(|c| if matches!(c, '_' | '-') { ' ' } else { c })
                .collect();
            let word = word.trim_matches(|c: char| !c.is_alphanumeric());
            let mut out = String::new();
            let chars: Vec<char> = word.chars().collect();
            for (i, c) in chars.iter().enumerate() {
                let inside_name = i > 0
                    && chars.get(i + 1).is_some_and(|n| n.is_alphanumeric())
                    && chars[i - 1].is_alphanumeric();
                if *c == '.' && inside_name {
                    out.push_str(dot);
                } else {
                    out.push(*c);
                }
            }
            out
        })
        .filter(|w| !w.trim().is_empty())
        .collect();
    let text = words.join(" ");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if !text.chars().any(char::is_alphanumeric) {
        return None;
    }
    let text: String = text.chars().take(MAX_SPOKEN_CHARS).collect();
    let text = text.trim();
    Some(match lang {
        Lang::En => format!("{text} so far."),
        Lang::Vi => format!("Tiến độ: {text}."),
    })
}

/// A tool name for people: `deep_work` becomes `deep work`.
pub fn friendly_tool(name: &str) -> String {
    name.replace(['_', '-'], " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn nothing_is_said_without_a_running_tool() {
        let now = Instant::now();
        assert!(!reassurance_due(Pacing::default(), None, None, 0, now));
    }

    #[test]
    fn the_first_reassurance_comes_after_twenty_seconds() {
        let t0 = Instant::now();
        let due = |at| reassurance_due(Pacing::default(), Some(t0), None, 0, t0 + secs(at));
        assert!(!due(19));
        assert!(due(20));
        assert!(due(95));
    }

    #[test]
    fn the_second_comes_sixty_seconds_after_the_first() {
        let t0 = Instant::now();
        let said = t0 + secs(20);
        let due = |after| {
            reassurance_due(
                Pacing::default(),
                Some(t0),
                Some(said),
                1,
                said + secs(after),
            )
        };
        assert!(!due(59));
        assert!(due(60));
    }

    #[test]
    fn after_that_every_two_minutes() {
        let t0 = Instant::now();
        let said = t0 + secs(80);
        let due = |after| {
            reassurance_due(
                Pacing::default(),
                Some(t0),
                Some(said),
                2,
                said + secs(after),
            )
        };
        assert!(!due(60));
        assert!(!due(119));
        assert!(due(120));
        // And it stays at two minutes for the third, fourth, ... too.
        assert!(!reassurance_due(
            Pacing::default(),
            Some(t0),
            Some(said),
            7,
            said + secs(90)
        ));
    }

    #[test]
    fn the_whole_schedule_is_20_80_200_320_seconds() {
        let t0 = Instant::now();
        let (mut said, mut last) = (0u32, None);
        let mut at = Vec::new();
        for s in 0..=400u64 {
            let now = t0 + secs(s);
            if reassurance_due(Pacing::default(), Some(t0), last, said, now) {
                at.push(s);
                said += 1;
                last = Some(now);
            }
        }
        assert_eq!(at, vec![20, 80, 200, 320]);
    }

    #[test]
    fn a_new_tool_does_not_reset_the_spacing() {
        // First said at 25 s; a second tool started at 40 s is 20 s old at 60 s, but the
        // second reassurance waits for 85 s (60 s after the first).
        let t0 = Instant::now();
        let said = t0 + secs(25);
        let second = t0 + secs(40);
        let due = |at| {
            reassurance_due(
                Pacing::default(),
                Some(second),
                Some(said),
                1,
                t0 + secs(at),
            )
        };
        assert!(!due(60));
        assert!(!due(84));
        assert!(due(85));
    }

    #[test]
    fn progress_is_spoken_in_a_sanitized_form() {
        let en = |m| spoken_progress(Lang::En, m);
        assert_eq!(
            en("Wrote parser.py").as_deref(),
            Some("Wrote parser dot py so far.")
        );
        assert_eq!(
            en("Wrote /Users/me/work/my_app/main.rs").as_deref(),
            Some("Wrote main dot rs so far.")
        );
        assert_eq!(
            en("**Created** `tests/test_it.py`.").as_deref(),
            Some("Created test it dot py so far.")
        );
        assert_eq!(
            spoken_progress(Lang::Vi, "Wrote parser.py").as_deref(),
            Some("Tiến độ: Wrote parser chấm py.")
        );
        assert_eq!(en("  \n "), None);
        assert_eq!(en("... ///"), None);
        let long = en(&"word ".repeat(100)).expect("speakable");
        assert!(long.chars().count() <= MAX_SPOKEN_CHARS + " so far.".len());
    }

    #[test]
    fn tool_names_are_readable() {
        assert_eq!(friendly_tool("deep_work"), "deep work");
        assert_eq!(friendly_tool("web-search"), "web search");
        assert_eq!(friendly_tool("weather"), "weather");
    }
}
