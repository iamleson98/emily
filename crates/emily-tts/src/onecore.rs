//! Windows' modern voices (OneCore: Ayumi, Haruka, Ichiro, Sayaka for Japanese; David, Zira,
//! Mark for English) through WinRT's `Windows.Media.SpeechSynthesis`. These are the voices a
//! Windows language pack installs; the older SAPI (`System.Speech`) list often does not show
//! them. Runs in the process (no PowerShell), with safe calls of the `windows` crate.

use std::io::Cursor;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use windows::Media::SpeechSynthesis::{SpeechSynthesizer, VoiceInformation};
use windows::Storage::Streams::DataReader;
use windows::core::HSTRING;

use crate::Speech;
use crate::error::TtsError;
use crate::routed::InstalledVoice;
use crate::system::wav_to_speech;

fn failed(what: &str, e: &windows::core::Error) -> TtsError {
    TtsError::Synthesis(format!("the Windows voice failed ({what}): {e}"))
}

/// A OneCore voice and how it is listed.
type Voice = (VoiceInformation, InstalledVoice);

/// How long the voice list is kept before Windows is asked again (a voice installed meanwhile
/// shows up after this).
const LIST_TTL: Duration = Duration::from_secs(300);

/// The voice list, kept so that a sentence does not list every voice again.
static CACHE: Mutex<Option<(Instant, Vec<Voice>)>> = Mutex::new(None);

/// Every OneCore voice, from the cache while it is fresh.
fn all() -> Result<Vec<Voice>, TtsError> {
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((at, voices)) = cache.as_ref()
        && at.elapsed() < LIST_TTL
    {
        return Ok(voices.clone());
    }
    let voices = list()?;
    *cache = Some((Instant::now(), voices.clone()));
    Ok(voices)
}

/// Every OneCore voice, with its display name and its language (`ja-JP` as `ja_JP`).
fn list() -> Result<Vec<Voice>, TtsError> {
    let voices = SpeechSynthesizer::AllVoices().map_err(|e| failed("listing", &e))?;
    let count = voices.Size().map_err(|e| failed("listing", &e))?;
    let mut out = Vec::new();
    for i in 0..count {
        let Ok(info) = voices.GetAt(i) else { continue };
        let (Ok(name), Ok(language)) = (info.DisplayName(), info.Language()) else {
            continue;
        };
        let (name, language) = (name.to_string(), language.to_string());
        if name.trim().is_empty() || language.trim().is_empty() {
            continue;
        }
        out.push((
            info,
            InstalledVoice {
                name: name.trim().to_owned(),
                locale: language.trim().replace('-', "_"),
            },
        ));
    }
    Ok(out)
}

/// The installed OneCore voices (empty when there are none or WinRT is not there).
pub(crate) fn voices() -> Vec<InstalledVoice> {
    match all() {
        Ok(list) => list.into_iter().map(|(_, v)| v).collect(),
        Err(e) => {
            tracing::debug!("no OneCore voices: {e}");
            Vec::new()
        }
    }
}

/// The OneCore speaking rate for a speed multiplier (it accepts 0.5 to 6).
fn rate(speed: f32) -> f64 {
    if speed.is_finite() {
        f64::from(speed).clamp(0.5, 6.0)
    } else {
        1.0
    }
}

/// Speak `text` with the OneCore voice `voice` (`None`: the system's default voice). `Ok(None)`
/// when `voice` is not a OneCore voice (the caller then asks SAPI).
pub(crate) fn synthesize(
    voice: Option<&str>,
    text: &str,
    speed: f32,
) -> Result<Option<Speech>, TtsError> {
    let chosen = match voice {
        Some(wanted) => match all()?
            .into_iter()
            .find(|(_, v)| v.name.eq_ignore_ascii_case(wanted))
        {
            Some((info, _)) => Some(info),
            None => return Ok(None),
        },
        None => None,
    };
    let synth = SpeechSynthesizer::new().map_err(|e| failed("starting", &e))?;
    if let Some(info) = &chosen {
        synth
            .SetVoice(info)
            .map_err(|e| failed("choosing the voice", &e))?;
    }
    synth
        .Options()
        .and_then(|o| o.SetSpeakingRate(rate(speed)))
        .map_err(|e| failed("setting the speed", &e))?;
    let stream = synth
        .SynthesizeTextToStreamAsync(&HSTRING::from(text))
        .and_then(|op| op.join())
        .map_err(|e| failed("speaking", &e))?;
    let size = stream.Size().map_err(|e| failed("reading", &e))?;
    let size = u32::try_from(size)
        .map_err(|_| TtsError::Synthesis("the Windows voice gave too much audio".into()))?;
    let reader = stream
        .GetInputStreamAt(0)
        .and_then(|input| DataReader::CreateDataReader(&input))
        .map_err(|e| failed("reading", &e))?;
    let loaded = reader
        .LoadAsync(size)
        .and_then(|op| op.join())
        .map_err(|e| failed("reading", &e))?;
    let mut bytes = vec![0u8; loaded as usize];
    reader
        .ReadBytes(&mut bytes)
        .map_err(|e| failed("reading", &e))?;
    wav_to_speech(Cursor::new(bytes)).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rate_follows_the_speed_within_what_windows_accepts() {
        assert_eq!(rate(1.0), 1.0);
        assert_eq!(rate(1.5), 1.5);
        assert_eq!(rate(0.1), 0.5);
        assert_eq!(rate(9.0), 6.0);
        assert_eq!(rate(f32::NAN), 1.0);
    }

    /// Runs on the Windows CI runner: the listing is well formed even when it is empty, and an
    /// unknown voice is handed back to SAPI rather than spoken by another voice.
    #[test]
    fn onecore_voices_are_listed_and_an_unknown_voice_is_not_claimed() {
        let list = voices();
        println!(
            "CI-FACT: OneCore voices ({}): {}",
            list.len(),
            list.iter()
                .map(|v| format!("{} [{}]", v.name, v.locale))
                .collect::<Vec<_>>()
                .join(", ")
        );
        for v in &list {
            assert!(!v.name.is_empty());
            assert!(v.locale.len() >= 2, "{v:?}");
            assert!(!v.locale.contains('-'), "{v:?}");
        }
        // Not a OneCore voice (or no OneCore at all): never spoken by some other voice.
        assert!(!matches!(
            synthesize(Some("No Such Voice 12345"), "Hello.", 1.0),
            Ok(Some(_))
        ));
    }

    /// Runs on the Windows CI runner when it has a OneCore voice: real audio, no speaker.
    #[test]
    fn a_onecore_voice_writes_sound() {
        let list = voices();
        let Some(first) = list.first() else {
            println!("CI-FACT: OneCore speech not checked: no OneCore voice installed");
            return;
        };
        let speech = synthesize(Some(&first.name), "Hello from Emily.", 1.0)
            .expect("speak")
            .expect("a listed voice is a OneCore voice");
        let loud = speech.samples.iter().any(|s| s.abs() > 0.01);
        println!(
            "CI-FACT: OneCore voice {} wrote {} samples at {} Hz",
            first.name,
            speech.samples.len(),
            speech.sample_rate
        );
        assert!(speech.samples.len() > 4_000, "{}", speech.samples.len());
        assert!(loud, "the audio is silent");
    }
}
