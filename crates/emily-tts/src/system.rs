//! The system voice: zero setup, decent quality. macOS uses `say`; Windows uses its modern
//! (OneCore) voices in the process, and SAPI (`System.Speech`) through PowerShell for a voice
//! only SAPI has.

use std::process::Command;

use crate::error::TtsError;
use crate::{Speech, TextToSpeech};

/// Output rate requested from `say`.
const SAY_SAMPLE_RATE: u32 = 22_050;
/// Approximate words per minute of `say` at its default rate.
#[cfg(target_os = "macos")]
const BASE_WPM: f32 = 175.0;

/// Speech from the system voice: macOS's built-in `say` command, or Windows SAPI.
#[derive(Debug, Clone)]
pub struct SystemTts {
    voice: Option<String>,
    speed: f32,
}

impl SystemTts {
    /// `voice` is a macOS voice name such as `Samantha` (`None` = system default). `speed` is a
    /// multiplier of the default speaking rate.
    pub fn new(voice: Option<String>, speed: f32) -> Self {
        let voice = voice.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
        Self { voice, speed }
    }

    /// Words per minute passed to `say -r`, clamped to a sane range.
    #[cfg(target_os = "macos")]
    fn wpm(&self) -> u32 {
        let speed = if self.speed.is_finite() {
            self.speed
        } else {
            1.0
        };
        (BASE_WPM * speed).round().clamp(80.0, 500.0) as u32
    }

    /// The argument vector for `say` (no shell is involved, so nothing needs escaping).
    /// `--` stops option parsing so text beginning with `-` is spoken, not interpreted.
    #[cfg(target_os = "macos")]
    fn args(&self, out: &std::path::Path, text: &str) -> Vec<std::ffi::OsString> {
        let mut args: Vec<std::ffi::OsString> = Vec::new();
        if let Some(v) = &self.voice {
            args.push("-v".into());
            args.push(v.into());
        }
        // Only override the rate when the user changed the speed: each voice has its own
        // natural default, and a fixed words-per-minute value is wrong for syllabic languages
        // (every syllable counts as a word, so 175 wpm sounds very slow).
        if (self.speed - 1.0).abs() > 0.01 {
            args.push("-r".into());
            args.push(self.wpm().to_string().into());
        }
        args.push("-o".into());
        args.push(out.into());
        args.push(format!("--data-format=LEI16@{SAY_SAMPLE_RATE}").into());
        args.push("--".into());
        args.push(text.into());
        args
    }
}

/// Remove `say` embedded commands (`[[rate 300]]`, `[[slnc 5000]]`, `[[ ... ]]`) from `text`, so
/// text from a model or a web page cannot steer the synthesiser. A `[[` with no closing `]]` is
/// dropped on its own.
pub(crate) fn strip_say_commands(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find("[[") {
        out.push_str(&rest[..open]);
        let after = &rest[open + 2..];
        rest = match after.find("]]") {
            Some(close) => &after[close + 2..],
            None => after,
        };
        // Keep the words on both sides apart.
        if !out.is_empty()
            && !out.ends_with(char::is_whitespace)
            && !rest.starts_with(char::is_whitespace)
        {
            out.push(' ');
        }
    }
    out.push_str(rest);
    out
}

/// Decode a WAV stream to mono f32. Integer PCM is scaled to -1..1; multi-channel audio is
/// averaged down to mono.
pub(crate) fn wav_to_speech<R: std::io::Read>(reader: R) -> Result<Speech, TtsError> {
    let mut wav = hound::WavReader::new(reader).map_err(|e| TtsError::Audio(e.to_string()))?;
    let spec = wav.spec();
    let audio_err = |e: hound::Error| TtsError::Audio(e.to_string());
    let interleaved: Vec<f32> = match (spec.sample_format, spec.bits_per_sample) {
        (hound::SampleFormat::Float, _) => wav
            .samples::<f32>()
            .collect::<Result<_, _>>()
            .map_err(audio_err)?,
        (hound::SampleFormat::Int, bits @ 1..=32) => {
            let scale = 1.0 / (1u64 << (bits - 1)) as f32;
            wav.samples::<i32>()
                .map(|s| s.map(|v| v as f32 * scale))
                .collect::<Result<_, _>>()
                .map_err(audio_err)?
        }
        (_, bits) => return Err(TtsError::Audio(format!("unsupported bit depth {bits}"))),
    };
    let channels = usize::from(spec.channels.max(1));
    let samples = if channels == 1 {
        interleaved
    } else {
        interleaved
            .chunks_exact(channels)
            .map(|frame| frame.iter().sum::<f32>() / channels as f32)
            .collect()
    };
    Ok(Speech {
        samples,
        sample_rate: spec.sample_rate,
    })
}

impl TextToSpeech for SystemTts {
    fn synthesize(&self, text: &str) -> Result<Speech, TtsError> {
        let text = strip_say_commands(text);
        let text = text.trim();
        if text.is_empty() {
            return Ok(Speech {
                samples: Vec::new(),
                sample_rate: SAY_SAMPLE_RATE,
            });
        }
        let speech = self.say(text)?;
        #[cfg(target_os = "macos")]
        if self.voice.is_none() && speech.samples.len() < MIN_SAMPLES {
            // The system voice can speak aloud but writes an empty file: Siri voices cannot be
            // rendered by `say -o`. Use a standard voice instead of saying nothing.
            let fallback = fallback_voice(text);
            tracing::warn!(
                fallback,
                "the system voice gave no audio (a Siri voice?); using a standard voice"
            );
            return SystemTts::new(Some(fallback.into()), self.speed).say(text);
        }
        Ok(speech)
    }
}

/// Fewer samples than this (0.1 s) for non-empty text means `say` produced no speech.
#[cfg(target_os = "macos")]
const MIN_SAMPLES: usize = SAY_SAMPLE_RATE as usize / 10;
/// A standard macOS voice that renders to files, for the script of `text`.
#[cfg(target_os = "macos")]
fn fallback_voice(text: &str) -> &'static str {
    match crate::lang::detect_language(text) {
        Some("zh") => "Tingting",
        Some("ja") => "Kyoko",
        _ => "Samantha",
    }
}

#[cfg(target_os = "macos")]
impl SystemTts {
    /// One `say` run into a temporary file, decoded.
    fn say(&self, text: &str) -> Result<Speech, TtsError> {
        // Unique temp file, deleted when `tmp` drops (including on error paths).
        let tmp = tempfile::Builder::new()
            .prefix("emily-say-")
            .suffix(".wav")
            .tempfile()
            .map_err(|source| TtsError::Io { path: None, source })?;
        let output = Command::new("say")
            .args(self.args(tmp.path(), text))
            .output()
            .map_err(|source| TtsError::Io { path: None, source })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(TtsError::Synthesis(format!(
                "`say` exited with {}: {}",
                output.status,
                stderr.trim()
            )));
        }
        let file = std::fs::File::open(tmp.path()).map_err(TtsError::io(tmp.path()))?;
        wav_to_speech(std::io::BufReader::new(file))
    }
}

/// The Windows speech script. It has no double quotes (so the command-line quoting cannot
/// change it) and takes everything from environment variables: the text is read from a file,
/// never put into the script.
#[cfg(windows)]
const SAPI_SCRIPT: &str = "$ErrorActionPreference = 'Stop'; \
Add-Type -AssemblyName System.Speech; \
$s = New-Object System.Speech.Synthesis.SpeechSynthesizer; \
if ($env:EMILY_TTS_VOICE) { $s.SelectVoice($env:EMILY_TTS_VOICE) }; \
$s.Rate = [int]$env:EMILY_TTS_RATE; \
$f = New-Object System.Speech.AudioFormat.SpeechAudioFormatInfo(22050, [System.Speech.AudioFormat.AudioBitsPerSample]::Sixteen, [System.Speech.AudioFormat.AudioChannel]::Mono); \
$s.SetOutputToWaveFile($env:EMILY_TTS_OUT, $f); \
$t = [System.IO.File]::ReadAllText($env:EMILY_TTS_TEXT, [System.Text.Encoding]::UTF8); \
$s.Speak($t); \
$s.Dispose()";

/// SAPI's speaking rate (-10..=10, 0 = normal) for a speed multiplier: about 10% per step.
#[cfg_attr(not(windows), allow(dead_code))]
fn sapi_rate(speed: f32) -> i32 {
    if !speed.is_finite() {
        return 0;
    }
    ((speed - 1.0) * 10.0).round().clamp(-10.0, 10.0) as i32
}

#[cfg(windows)]
impl SystemTts {
    /// The OneCore voice when it is one (or for the default voice), else SAPI.
    fn say(&self, text: &str) -> Result<Speech, TtsError> {
        match crate::onecore::synthesize(self.voice.as_deref(), text, self.speed) {
            Ok(Some(speech)) => return Ok(speech),
            // Not a OneCore voice: SAPI may have it.
            Ok(None) => {}
            Err(e) => tracing::warn!("the Windows OneCore voice failed, trying SAPI: {e}"),
        }
        self.say_sapi(text)
    }

    /// One SAPI run into a temporary file, decoded. The text goes in a file and the options in
    /// environment variables of a fixed script; nothing is spliced into the script.
    fn say_sapi(&self, text: &str) -> Result<Speech, TtsError> {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: no console window flashes up.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        // Unique temp files, deleted when the paths drop (including on error paths). The
        // handles are closed so that PowerShell can open the files.
        let temp = |suffix: &str| {
            tempfile::Builder::new()
                .prefix("emily-say-")
                .suffix(suffix)
                .tempfile()
                .map(tempfile::NamedTempFile::into_temp_path)
                .map_err(|source| TtsError::Io { path: None, source })
        };
        let text_file = temp(".txt")?;
        let wav_file = temp(".wav")?;
        std::fs::write(&text_file, text).map_err(TtsError::io(text_file.to_path_buf()))?;
        let output = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", SAPI_SCRIPT])
            .env("EMILY_TTS_TEXT", text_file.as_os_str())
            .env("EMILY_TTS_OUT", wav_file.as_os_str())
            .env("EMILY_TTS_RATE", sapi_rate(self.speed).to_string())
            .env("EMILY_TTS_VOICE", self.voice.as_deref().unwrap_or(""))
            .stdin(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|source| TtsError::Io { path: None, source })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(TtsError::Synthesis(format!(
                "the Windows voice failed ({}): {}",
                output.status,
                stderr.trim()
            )));
        }
        let file = std::fs::File::open(&wav_file).map_err(TtsError::io(wav_file.to_path_buf()))?;
        wav_to_speech(std::io::BufReader::new(file))
    }
}

/// Other systems have no system voice; the router falls back to another backend.
#[cfg(not(any(target_os = "macos", windows)))]
impl SystemTts {
    fn say(&self, _text: &str) -> Result<Speech, TtsError> {
        Err(TtsError::Synthesis(
            "there is no system voice on this platform".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn wav_bytes(
        spec: hound::WavSpec,
        write: impl FnOnce(&mut hound::WavWriter<&mut Cursor<Vec<u8>>>),
    ) -> Vec<u8> {
        let mut cur = Cursor::new(Vec::new());
        {
            let mut w = hound::WavWriter::new(&mut cur, spec).expect("writer");
            write(&mut w);
            w.finalize().expect("finalize");
        }
        cur.into_inner()
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_fallback_voice_matches_the_script() {
        assert_eq!(fallback_voice("Hello there"), "Samantha");
        assert_eq!(fallback_voice("今天天气怎么样？"), "Tingting");
        assert_eq!(fallback_voice("こんにちは"), "Kyoko");
    }

    #[test]
    fn sapi_rate_follows_the_speed() {
        assert_eq!(sapi_rate(1.0), 0);
        assert_eq!(sapi_rate(1.5), 5);
        assert_eq!(sapi_rate(0.5), -5);
        assert_eq!(sapi_rate(9.0), 10);
        assert_eq!(sapi_rate(0.0), -10);
        assert_eq!(sapi_rate(f32::NAN), 0);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn rate_mapping() {
        assert_eq!(SystemTts::new(None, 1.0).wpm(), 175);
        assert_eq!(SystemTts::new(None, 1.5).wpm(), 263);
        assert_eq!(SystemTts::new(None, 0.1).wpm(), 80);
        assert_eq!(SystemTts::new(None, f32::NAN).wpm(), 175);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn args_pass_text_verbatim_after_double_dash() {
        let tts = SystemTts::new(Some("Samantha".into()), 1.0);
        let args = tts.args(
            std::path::Path::new("/tmp/x.wav"),
            "-v rm -rf; $(echo hi) \"q\"",
        );
        let strs: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(strs[..2], ["-v", "Samantha"]);
        assert!(strs.contains(&"--data-format=LEI16@22050".to_owned()));
        let dd = strs.iter().position(|a| a == "--").expect("--");
        assert_eq!(strs[dd + 1], "-v rm -rf; $(echo hi) \"q\"");
        assert_eq!(dd + 2, strs.len());
        let no_voice = SystemTts::new(Some("  ".into()), 1.0).args(std::path::Path::new("o"), "hi");
        assert_ne!(no_voice[0], std::ffi::OsString::from("-v"));
    }

    /// Runs on the Windows CI runner: SAPI's list is well formed even when it is empty, and a
    /// listed voice writes a WAV with sound in it (no speaker is involved).
    #[cfg(windows)]
    #[test]
    fn sapi_lists_its_voices_and_one_writes_sound() {
        let list = crate::routed::installed_sapi_voices();
        println!(
            "CI-FACT: SAPI voices ({}): {}",
            list.len(),
            list.iter()
                .map(|v| format!("{} [{}]", v.name, v.locale))
                .collect::<Vec<_>>()
                .join(", ")
        );
        for v in &list {
            assert!(!v.name.is_empty());
            assert!(!v.locale.contains('-'), "{v:?}");
        }
        let Some(first) = list.first() else {
            println!("CI-FACT: SAPI speech not checked: no SAPI voice installed");
            return;
        };
        let speech = SystemTts::new(Some(first.name.clone()), 1.0)
            .say_sapi("Hello from Emily.")
            .expect("SAPI speaks");
        println!(
            "CI-FACT: SAPI voice {} wrote {} samples",
            first.name,
            speech.samples.len()
        );
        assert_eq!(speech.sample_rate, 22_050);
        assert!(speech.samples.len() > 4_000, "{}", speech.samples.len());
        assert!(speech.samples.iter().any(|s| s.abs() > 0.01), "silent");
    }

    #[test]
    fn decodes_i16_mono() {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 22_050,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let bytes = wav_bytes(spec, |w| {
            for s in [0i16, 16_384, -16_384, i16::MAX, i16::MIN] {
                w.write_sample(s).expect("sample");
            }
        });
        let speech = wav_to_speech(Cursor::new(bytes)).expect("decode");
        assert_eq!(speech.sample_rate, 22_050);
        assert_eq!(speech.samples.len(), 5);
        assert!((speech.samples[1] - 0.5).abs() < 1e-6);
        assert!((speech.samples[2] + 0.5).abs() < 1e-6);
        assert!(speech.samples[3] < 1.0 && speech.samples[3] > 0.999);
        assert_eq!(speech.samples[4], -1.0);
    }

    #[test]
    fn downmixes_stereo() {
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 8_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let bytes = wav_bytes(spec, |w| {
            for s in [16_384i16, 0, 16_384, -16_384] {
                w.write_sample(s).expect("sample");
            }
        });
        let speech = wav_to_speech(Cursor::new(bytes)).expect("decode");
        assert_eq!(speech.samples.len(), 2);
        assert!((speech.samples[0] - 0.25).abs() < 1e-6);
        assert!(speech.samples[1].abs() < 1e-6);
    }

    #[test]
    fn decodes_float_and_rejects_garbage() {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 16_000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let bytes = wav_bytes(spec, |w| w.write_sample(0.25f32).expect("sample"));
        assert_eq!(
            wav_to_speech(Cursor::new(bytes)).expect("decode").samples,
            vec![0.25]
        );
        assert!(matches!(
            wav_to_speech(Cursor::new(b"nope".to_vec())),
            Err(TtsError::Audio(_))
        ));
    }

    #[test]
    fn say_commands_are_stripped() {
        assert_eq!(strip_say_commands("plain text"), "plain text");
        assert_eq!(strip_say_commands("a [[rate 300]] b"), "a  b");
        assert_eq!(strip_say_commands("a[[slnc 5000]]b"), "a b");
        assert_eq!(strip_say_commands("[[ volm 0 ]]hello"), "hello");
        assert_eq!(strip_say_commands("x [[a]] y [[b]] z"), "x  y  z");
        // Lone openers are dropped; a stray closer is harmless text.
        assert_eq!(
            strip_say_commands("open [[ never closed"),
            "open  never closed"
        );
        assert_eq!(strip_say_commands("[["), "");
        assert_eq!(strip_say_commands("a ]] b"), "a ]] b");
        assert_eq!(strip_say_commands("[[[[x]]"), "");
        // Single brackets are ordinary text.
        assert_eq!(strip_say_commands("array[0] [1]"), "array[0] [1]");
    }

    #[test]
    fn command_only_text_does_not_spawn() {
        let speech = SystemTts::new(None, 1.0)
            .synthesize("[[slnc 5000]]")
            .expect("empty");
        assert!(speech.samples.is_empty());
    }

    #[test]
    fn empty_text_does_not_spawn() {
        let speech = SystemTts::new(None, 1.0).synthesize("   ").expect("empty");
        assert!(speech.samples.is_empty());
        assert_eq!(speech.sample_rate, 22_050);
    }

    /// Runs the real macOS `say` binary.
    #[cfg(target_os = "macos")]
    #[test]
    fn say_synthesizes_real_audio() {
        let speech = SystemTts::new(None, 1.0)
            .synthesize("Hello from Emily.")
            .expect("say");
        assert_eq!(speech.sample_rate, 22_050);
        assert!(
            speech.samples.len() > 4_000,
            "only {} samples",
            speech.samples.len()
        );
        assert!(
            speech.samples.iter().any(|s| s.abs() > 0.01),
            "audio is silent"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn say_handles_text_starting_with_dash() {
        let speech = SystemTts::new(None, 1.5)
            .synthesize("-v is not an option here")
            .expect("say");
        assert!(!speech.samples.is_empty());
    }
}
