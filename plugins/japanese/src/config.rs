//! The `[plugins.japanese]` settings.

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::score::Limits;

/// Smallest and largest `new_per_day`.
pub(crate) const NEW_PER_DAY: (i64, i64) = (1, 20);
/// Smallest and largest `pause_ms`.
pub(crate) const PAUSE_MS: (i64, i64) = (500, 4000);

/// Settings of the tutor. Every key is optional.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    /// The VOICEVOX voice used for the reading and the pitch (`No.7/アナウンス`; a leading
    /// `voicevox:` is accepted).
    pub voice: String,
    /// New words added to a day's practice (1 to 20).
    pub new_per_day: u32,
    /// How long a pause ends the user's turn while practising, in milliseconds (500 to 4000).
    pub pause_ms: u32,
    /// How sure the scorer must be before it corrects a sound.
    pub strictness: Strictness,
}

/// How picky the pronunciation scoring is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Strictness {
    /// Correct only clear mistakes.
    Gentle,
    /// The tuned default.
    #[default]
    Normal,
    /// Correct smaller slips too (more false alarms).
    Strict,
}

impl Strictness {
    /// The log-likelihood margin a competing mistake must win by (tuned in Phase 0: 5 caught
    /// 21 of 26 mistakes with 4 false alarms in 55 right takes).
    pub fn margin(self) -> f64 {
        match self {
            Self::Gentle => 7.0,
            Self::Normal => 5.0,
            Self::Strict => 3.0,
        }
    }
}

impl Strictness {
    /// All the thresholds of the scorer (see [`Limits`]; tuned on the Phase 0 bench).
    pub fn limits(self) -> Limits {
        let (len_ratio, len_combo_gain, len_combo_vowel, len_combo_other, pitch_st) = match self {
            Self::Gentle => (0.2, 0.7, 0.95, 0.7, 2.0),
            Self::Normal => (0.3, 0.5, 1.05, 0.8, 1.0),
            Self::Strict => (0.4, 0.3, 1.15, 0.9, 0.5),
        };
        Limits {
            margin: self.margin(),
            len_ratio,
            len_combo_gain,
            len_combo_vowel,
            len_combo_other,
            pitch_st,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            voice: "No.7/アナウンス".to_owned(),
            new_per_day: 5,
            pause_ms: 1200,
            strictness: Strictness::Normal,
        }
    }
}

impl Config {
    /// Parse and check the plugin's table (without `enabled`).
    pub fn from_value(value: toml::Value) -> Result<Self> {
        let config: Self = value
            .try_into()
            .context("invalid [plugins.japanese] settings")?;
        let (low, high) = NEW_PER_DAY;
        if !(low..=high).contains(&i64::from(config.new_per_day)) {
            bail!(
                "[plugins.japanese] new_per_day must be between {low} and {high} (it is {})",
                config.new_per_day
            );
        }
        let (low, high) = PAUSE_MS;
        if !(low..=high).contains(&i64::from(config.pause_ms)) {
            bail!(
                "[plugins.japanese] pause_ms must be between {low} and {high} (it is {})",
                config.pause_ms
            );
        }
        Ok(config)
    }

    /// The voice spec for VOICEVOX, without a `voicevox:` prefix.
    pub fn voice_spec(&self) -> &str {
        let voice = self.voice.trim();
        voice.strip_prefix("voicevox:").unwrap_or(voice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<Config> {
        Config::from_value(toml::from_str::<toml::Value>(text).unwrap())
    }

    #[test]
    fn defaults() {
        let config = parse("").unwrap();
        assert_eq!(config, Config::default());
        assert_eq!(config.voice, "No.7/アナウンス");
        assert_eq!((config.new_per_day, config.pause_ms), (5, 1200));
        assert_eq!(config.strictness.margin(), 5.0);
    }

    #[test]
    fn strictness_is_a_word() {
        assert_eq!(
            parse("strictness = \"gentle\"").unwrap().strictness,
            Strictness::Gentle
        );
        assert_eq!(
            parse("strictness = \"strict\"")
                .unwrap()
                .strictness
                .margin(),
            3.0
        );
        assert!(parse("strictness = \"very\"").is_err());
    }

    #[test]
    fn stricter_means_every_threshold_flags_more() {
        let (g, n, s) = (
            Strictness::Gentle.limits(),
            Strictness::Normal.limits(),
            Strictness::Strict.limits(),
        );
        assert_eq!(n.margin, 5.0);
        assert!(g.margin > n.margin && n.margin > s.margin);
        assert!(g.len_ratio < n.len_ratio && n.len_ratio < s.len_ratio);
        assert!(g.len_combo_gain > n.len_combo_gain && n.len_combo_gain > s.len_combo_gain);
        assert!(g.len_combo_vowel < n.len_combo_vowel && n.len_combo_vowel < s.len_combo_vowel);
        assert!(g.len_combo_other < n.len_combo_other && n.len_combo_other < s.len_combo_other);
        assert!(g.pitch_st > n.pitch_st && n.pitch_st > s.pitch_st);
    }

    #[test]
    fn every_key_can_be_set() {
        let config =
            parse("voice = \"voicevox:No.7/ノーマル\"\nnew_per_day = 8\npause_ms = 2000").unwrap();
        assert_eq!(config.voice_spec(), "No.7/ノーマル");
        assert_eq!((config.new_per_day, config.pause_ms), (8, 2000));
    }

    #[test]
    fn limits_are_inclusive() {
        for text in [
            "new_per_day = 1",
            "new_per_day = 20",
            "pause_ms = 500",
            "pause_ms = 4000",
        ] {
            assert!(parse(text).is_ok(), "{text}");
        }
    }

    #[test]
    fn bad_values_are_explained() {
        for (text, needle) in [
            (
                "new_per_day = 0",
                "new_per_day must be between 1 and 20 (it is 0)",
            ),
            ("new_per_day = 21", "new_per_day must be between 1 and 20"),
            ("pause_ms = 499", "pause_ms must be between 500 and 4000"),
            ("pause_ms = 4001", "pause_ms must be between 500 and 4000"),
        ] {
            let message = format!("{:#}", parse(text).unwrap_err());
            assert!(message.contains(needle), "{text}: {message}");
        }
    }

    #[test]
    fn unknown_keys_and_wrong_types_are_errors() {
        let unknown = format!("{:#}", parse("speed = 1").unwrap_err());
        assert!(unknown.contains("speed"), "{unknown}");
        let wrong = format!("{:#}", parse("new_per_day = \"many\"").unwrap_err());
        assert!(wrong.contains("new_per_day"), "{wrong}");
        assert!(parse("new_per_day = -3").is_err());
    }
}
