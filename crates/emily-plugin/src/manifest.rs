//! How a plugin describes itself: its name, its blurb, its settings and its status lines. The
//! Settings window draws any plugin from this, with no plugin-specific code.

/// What a plugin tells the app about itself. Everything is `'static`, so a plugin can write it
/// as a `const`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// Short stable name, `[a-z0-9_]`: the `[plugins.<id>]` config table.
    pub id: &'static str,
    /// The name shown to the user.
    pub title: &'static str,
    /// One line about what the plugin does.
    pub blurb: &'static str,
    /// Whether the plugin is on when the config has no `enabled` for it.
    pub enabled_by_default: bool,
    /// The settings the user may change, in the order they are shown.
    pub settings: &'static [Setting],
}

impl Manifest {
    /// The setting with this config key.
    pub fn setting(&self, key: &str) -> Option<&'static Setting> {
        self.settings.iter().find(|s| s.key == key)
    }
}

/// One setting of a plugin: a key in `[plugins.<id>]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Setting {
    /// The config key.
    pub key: &'static str,
    /// The name shown to the user.
    pub label: &'static str,
    /// A short sentence under the name.
    pub description: &'static str,
    /// What kind of value it holds, and its limits and default.
    pub kind: SettingKind,
}

/// The kind of value a [`Setting`] holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingKind {
    /// A whole number from `min` to `max`, moving in steps of `step` from `min`.
    Number {
        /// The smallest value.
        min: i64,
        /// The largest value.
        max: i64,
        /// The distance between allowed values (at least 1).
        step: i64,
        /// The value when the config has none.
        default: i64,
        /// How to show it.
        unit: Unit,
    },
    /// One word out of a fixed list.
    Choice {
        /// `(config word, label shown)` pairs, in the order they are shown.
        options: &'static [(&'static str, &'static str)],
        /// The config word used when the config has none.
        default: &'static str,
    },
    /// On or off.
    Toggle {
        /// The value when the config has none.
        default: bool,
    },
}

/// How a number is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    /// As it is.
    Plain,
    /// The number is milliseconds; shown in seconds, like `1.2 s`.
    Millis,
}

impl Unit {
    /// The number as the user reads it.
    pub fn show(self, value: i64) -> String {
        match self {
            Self::Plain => value.to_string(),
            Self::Millis => format!("{:.1} s", value as f64 / 1000.0),
        }
    }
}

/// The value of a setting.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Value {
    /// For [`SettingKind::Number`].
    Number(i64),
    /// For [`SettingKind::Choice`]: the config word.
    Choice(String),
    /// For [`SettingKind::Toggle`].
    Toggle(bool),
}

impl Setting {
    /// The value used when the config has none.
    pub fn default_value(&self) -> Value {
        match &self.kind {
            SettingKind::Number { default, .. } => Value::Number(*default),
            SettingKind::Choice { default, .. } => Value::Choice((*default).to_owned()),
            SettingKind::Toggle { default } => Value::Toggle(*default),
        }
    }

    /// The value in a config file, if it is the right type and allowed.
    pub fn from_toml(&self, value: &toml::Value) -> Option<Value> {
        let value = match (&self.kind, value) {
            (SettingKind::Number { .. }, toml::Value::Integer(n)) => Value::Number(*n),
            (SettingKind::Choice { .. }, toml::Value::String(s)) => Value::Choice(s.clone()),
            (SettingKind::Toggle { .. }, toml::Value::Boolean(b)) => Value::Toggle(*b),
            _ => return None,
        };
        self.check(&value).ok().map(|()| value)
    }

    /// The value as it is written to a config file.
    pub fn to_toml(value: &Value) -> toml::Value {
        match value {
            Value::Number(n) => toml::Value::Integer(*n),
            Value::Choice(s) => toml::Value::String(s.clone()),
            Value::Toggle(b) => toml::Value::Boolean(*b),
        }
    }

    /// Is this value allowed? The error says why, in words for the user.
    pub fn check(&self, value: &Value) -> Result<(), String> {
        let label = self.label;
        match (&self.kind, value) {
            (
                SettingKind::Number {
                    min,
                    max,
                    step,
                    unit,
                    ..
                },
                Value::Number(n),
            ) => {
                if !(*min..=*max).contains(n) {
                    let (min, max) = (unit.show(*min), unit.show(*max));
                    Err(format!("{label} must be between {min} and {max}."))
                } else if (n - min) % (*step).max(1) != 0 {
                    let step = unit.show(*step);
                    Err(format!("{label} must go up in steps of {step}."))
                } else {
                    Ok(())
                }
            }
            (SettingKind::Choice { options, .. }, Value::Choice(word)) => {
                if options.iter().any(|(w, _)| w == word) {
                    Ok(())
                } else {
                    Err(format!("{label} has no choice called \"{word}\"."))
                }
            }
            (SettingKind::Toggle { .. }, Value::Toggle(_)) => Ok(()),
            _ => Err(format!("{label} has the wrong kind of value.")),
        }
    }
}

/// One read-only line about a plugin's state, shown under its settings (for example whether an
/// optional model is installed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// The name shown to the user.
    pub label: String,
    /// Good (shown in the success colour) or not.
    pub on: bool,
    /// The short text on the right.
    pub value: String,
    /// A short sentence under the name.
    pub description: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    const NUMBER: Setting = Setting {
        key: "n",
        label: "Count",
        description: "",
        kind: SettingKind::Number {
            min: 100,
            max: 500,
            step: 100,
            default: 200,
            unit: Unit::Millis,
        },
    };
    const CHOICE: Setting = Setting {
        key: "c",
        label: "Mode",
        description: "",
        kind: SettingKind::Choice {
            options: &[("a", "A"), ("b", "B")],
            default: "b",
        },
    };
    const TOGGLE: Setting = Setting {
        key: "t",
        label: "Flag",
        description: "",
        kind: SettingKind::Toggle { default: true },
    };

    #[test]
    fn defaults_are_the_declared_ones() {
        assert_eq!(NUMBER.default_value(), Value::Number(200));
        assert_eq!(CHOICE.default_value(), Value::Choice("b".into()));
        assert_eq!(TOGGLE.default_value(), Value::Toggle(true));
    }

    #[test]
    fn numbers_must_be_in_range_and_on_a_step() {
        for n in [100, 300, 500] {
            assert!(NUMBER.check(&Value::Number(n)).is_ok(), "{n}");
        }
        for n in [99, 501, 150] {
            let error = NUMBER.check(&Value::Number(n)).unwrap_err();
            assert!(error.starts_with("Count"), "{error}");
        }
    }

    #[test]
    fn choices_must_be_listed_and_kinds_must_match() {
        assert!(CHOICE.check(&Value::Choice("a".into())).is_ok());
        assert!(CHOICE.check(&Value::Choice("z".into())).is_err());
        assert!(CHOICE.check(&Value::Toggle(true)).is_err());
        assert!(TOGGLE.check(&Value::Toggle(false)).is_ok());
    }

    #[test]
    fn config_values_convert_both_ways() {
        assert_eq!(
            NUMBER.from_toml(&toml::Value::Integer(300)),
            Some(Value::Number(300))
        );
        assert_eq!(NUMBER.from_toml(&toml::Value::Integer(7)), None);
        assert_eq!(NUMBER.from_toml(&toml::Value::String("x".into())), None);
        assert_eq!(
            Setting::to_toml(&Value::Choice("a".into())),
            toml::Value::String("a".into())
        );
    }

    #[test]
    fn milliseconds_are_shown_as_seconds() {
        assert_eq!(Unit::Millis.show(1200), "1.2 s");
        assert_eq!(Unit::Plain.show(5), "5");
    }
}
