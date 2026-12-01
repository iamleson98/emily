//! The `[plugins.japanese]` settings.

use anyhow::{Context, Result, bail};
use serde::Deserialize;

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
}

impl Default for Config {
    fn default() -> Self {
        Self {
            voice: "No.7/アナウンス".to_owned(),
            new_per_day: 5,
            pause_ms: 1200,
        }
    }
}

impl Config {
    /// Parse and check the plugin's table (without `enabled`).
    pub fn from_value(value: toml::Value) -> Result<Self> {
        let config: Self = value
            .try_into()
            .context("invalid [plugins.japanese] settings")?;
        if !(1..=20).contains(&config.new_per_day) {
            bail!(
                "[plugins.japanese] new_per_day must be between 1 and 20 (it is {})",
                config.new_per_day
            );
        }
        if !(500..=4000).contains(&config.pause_ms) {
            bail!(
                "[plugins.japanese] pause_ms must be between 500 and 4000 (it is {})",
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
