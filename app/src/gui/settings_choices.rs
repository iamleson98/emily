//! The short lists of choices some settings offer, in plain words.
//!
//! The config holds exact values (`["en", "ja"]`, `900` seconds); the window offers a few
//! sensible ones. A value from the config file that is not on the list is kept and shown as it
//! is, so opening the window never changes a setting by itself.

/// The languages the user may speak, as the drop-down offers them: (stored value, label). The
/// stored value is the config's list joined by commas; empty is "any language".
const LANGUAGE_CHOICES: [(&str, &str); 4] = [
    ("en", "English"),
    ("en,ja", "English and Japanese"),
    ("ja", "Japanese"),
    ("", "Any language (I work it out)"),
];

/// How long the speech models stay in memory without use: (seconds, label). 0 is "always".
const UNLOAD_CHOICES: [(u32, &str); 4] = [
    (300, "5 minutes"),
    (900, "15 minutes"),
    (1800, "30 minutes"),
    (0, "Always (uses more memory)"),
];

/// The config's language list as one value, such as `"en,ja"`.
pub fn languages_to_text(languages: &[String]) -> String {
    languages.join(",")
}

/// The language list from a stored value. Spaces and capitals are forgiven.
pub fn languages_from_text(text: &str) -> Vec<String> {
    text.split(',')
        .map(|l| l.trim().to_lowercase())
        .filter(|l| !l.is_empty())
        .collect()
}

/// Is every entry a two-letter language code?
pub fn languages_valid(languages: &[String]) -> bool {
    languages
        .iter()
        .all(|l| l.len() == 2 && l.chars().all(|c| c.is_ascii_lowercase()))
}

/// The options of the "Languages I speak" drop-down, with `current` added when it is not one
/// of the usual ones.
pub fn language_options(current: &str) -> Vec<(String, String)> {
    let mut options: Vec<(String, String)> = LANGUAGE_CHOICES
        .iter()
        .map(|(v, l)| ((*v).to_owned(), (*l).to_owned()))
        .collect();
    if !options.iter().any(|(v, _)| v == current) {
        options.push((current.to_owned(), current.replace(',', ", ")));
    }
    options
}

/// The options of the "Keep models ready" drop-down, with `current` added when it is not one of
/// the usual ones.
pub fn unload_options(current: u32) -> Vec<(String, String)> {
    let mut options: Vec<(String, String)> = UNLOAD_CHOICES
        .iter()
        .map(|(secs, label)| (secs.to_string(), (*label).to_owned()))
        .collect();
    if !UNLOAD_CHOICES.iter().any(|(secs, _)| *secs == current) {
        options.push((current.to_string(), duration_label(current)));
    }
    options
}

/// `90` becomes "90 seconds", `600` becomes "10 minutes".
fn duration_label(secs: u32) -> String {
    if secs >= 60 && secs.is_multiple_of(60) {
        format!("{} minutes", secs / 60)
    } else {
        format!("{secs} seconds")
    }
}

/// Whether "Talk over me" would work with the devices chosen in the form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TalkOver {
    /// It would.
    Works,
    /// It would not: a device is named and it is not a headset, or echo cancelling is off.
    Off,
    /// The speaker is the system default and its name is not known, so a headset cannot be
    /// ruled in or out.
    Unsure,
}

/// The same rule the assistant uses (`AudioConfig::use_barge_in` and `headset_barge_in_mode`),
/// applied to the devices in the form. `audio` is the config's audio section (its echo and
/// headset switches count), `default_output` the system speaker's name when it is known.
pub fn talk_over(
    audio: &emily_core::config::AudioConfig,
    input: &str,
    output: &str,
    default_output: Option<&str>,
) -> TalkOver {
    let mut audio = audio.clone();
    audio.input_device = input.trim().to_owned();
    audio.output_device = output.trim().to_owned();
    audio.barge_in = true;
    if audio.use_barge_in() || audio.headset_barge_in_mode(default_output).is_ok() {
        return TalkOver::Works;
    }
    // Without the speaker's name, a named headset microphone might still be fine.
    let unknown_speaker = audio.output_device.is_empty() && default_output.is_none();
    if unknown_speaker
        && audio.echo_cancel
        && audio.headset_barge_in
        && !audio.input_device.is_empty()
    {
        return TalkOver::Unsure;
    }
    TalkOver::Off
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn languages_round_trip_and_forgive_typing() {
        let list = languages_from_text(" EN, ja ,");
        assert_eq!(list, ["en", "ja"]);
        assert_eq!(languages_to_text(&list), "en,ja");
        assert!(languages_from_text("").is_empty());
        assert!(languages_valid(&list) && languages_valid(&[]));
        assert!(!languages_valid(&["english".to_owned()]));
    }

    #[test]
    fn an_unusual_value_stays_on_the_list() {
        assert_eq!(language_options("en").len(), 4);
        let odd = language_options("en,vi");
        assert_eq!(odd.len(), 5);
        assert_eq!(odd[4], ("en,vi".to_owned(), "en, vi".to_owned()));
        assert_eq!(unload_options(900).len(), 4);
        let odd = unload_options(600);
        assert_eq!(odd[4], ("600".to_owned(), "10 minutes".to_owned()));
        assert_eq!(unload_options(45)[4].1, "45 seconds");
    }

    #[test]
    fn talking_over_follows_the_assistants_own_rule() {
        use emily_core::config::AudioConfig;
        let audio = AudioConfig::default();
        assert_eq!(talk_over(&audio, "", "", None), TalkOver::Works);
        assert_eq!(
            talk_over(&audio, "Jabra Headset", "Jabra Headset", None),
            TalkOver::Works
        );
        assert_eq!(
            talk_over(&audio, "USB Mic", "Desk speakers", None),
            TalkOver::Off
        );
        assert_eq!(talk_over(&audio, "", "Desk speakers", None), TalkOver::Off);
        // A headset microphone with the default speaker: depends on what the speaker is.
        assert_eq!(
            talk_over(&audio, "AirPods Headphones", "", None),
            TalkOver::Unsure
        );
        assert_eq!(
            talk_over(&audio, "AirPods Headphones", "", Some("AirPods Headphones")),
            TalkOver::Works
        );
        assert_eq!(
            talk_over(&audio, "AirPods Headphones", "", Some("MacBook Speakers")),
            TalkOver::Off
        );
        // The switches in the config count too.
        let off = AudioConfig {
            echo_cancel: false,
            ..AudioConfig::default()
        };
        assert_eq!(talk_over(&off, "", "", None), TalkOver::Off);
        let no_headset = AudioConfig {
            headset_barge_in: false,
            ..AudioConfig::default()
        };
        assert_eq!(
            talk_over(&no_headset, "Jabra Headset", "Jabra Headset", None),
            TalkOver::Off
        );
    }

    #[test]
    fn unloading_never_is_zero() {
        let options = unload_options(300);
        assert!(
            options
                .iter()
                .any(|(v, l)| v == "0" && l.starts_with("Always"))
        );
    }
}
