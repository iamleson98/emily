//! The result of an eval run: per-item scores, aggregates, the JSON format and the text report.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use super::wer::rate;

/// Current report format.
pub const REPORT_VERSION: u32 = 1;
/// How many of the worst items the text report lists.
pub const WORST_COUNT: usize = 5;

/// The configuration a run used, so two reports can be compared knowing what differed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    /// `stt.model` from the config.
    pub model: String,
    /// `stt.languages` from the config.
    pub languages: Vec<String>,
    /// `stt.beam_size` from the config.
    pub beam_size: u32,
    /// The effective vocabulary: config terms plus names mined from memory.
    pub vocabulary: Vec<String>,
    /// `audio.end_silence_ms`, used for the end-of-turn simulation.
    pub end_silence_ms: u32,
    /// `audio.min_speech_ms`, used for the end-of-turn simulation.
    pub min_speech_ms: u32,
}

/// Simulated end-of-turn timing for one recording (see `javis_audio::replay_endpointing`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Eot {
    /// Milliseconds from the last speech to the end-of-speech event; negative when the speaker
    /// would have been cut off. `None` when it never fired.
    pub delay_after_speech_ms: Option<i64>,
    /// Milliseconds from the end of the audio to the event.
    pub delay_after_audio_ms: Option<i64>,
    /// The speaker paused longer than the end-silence setting and would have been cut off.
    pub cut_off: bool,
}

/// The score of one recording.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ItemResult {
    /// Prompt id.
    pub id: String,
    /// Reference text.
    pub text: String,
    /// Expected language.
    pub lang: String,
    /// What the recogniser heard (empty when it failed or heard nothing).
    pub hypothesis: String,
    /// Words in the normalised reference.
    pub ref_words: usize,
    /// Word errors.
    pub errors: usize,
    /// Word error rate.
    pub wer: f64,
    /// Language the recogniser reported.
    pub detected: Option<String>,
    /// Recogniser confidence, 0 to 1.
    pub confidence: f32,
    /// Recognition time in milliseconds.
    pub stt_ms: u64,
    /// Length of the recording in milliseconds.
    pub audio_ms: u64,
    /// End-of-turn simulation.
    pub eot: Eot,
    /// Why recognition failed, if it did.
    #[serde(default)]
    pub error: Option<String>,
}

/// Aggregate over a group of items.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Group {
    /// Number of items.
    pub items: usize,
    /// Total reference words.
    pub ref_words: usize,
    /// Total word errors.
    pub errors: usize,
    /// Micro-averaged WER (total errors over total words).
    pub wer: f64,
    /// Mean confidence.
    pub avg_confidence: f64,
    /// Mean recognition time in milliseconds.
    pub avg_stt_ms: f64,
    /// Mean end-of-turn delay after the last speech, over items where it fired.
    pub avg_eot_delay_ms: Option<f64>,
    /// Items where end-of-speech would have cut the speaker off.
    pub cut_offs: usize,
    /// Items whose recognition failed.
    pub failures: usize,
}

impl Group {
    /// Aggregate `items`.
    pub fn of<'a>(items: impl IntoIterator<Item = &'a ItemResult>) -> Self {
        let items: Vec<&ItemResult> = items.into_iter().collect();
        let n = items.len().max(1) as f64;
        let ref_words = items.iter().map(|i| i.ref_words).sum();
        let errors = items.iter().map(|i| i.errors).sum();
        let delays: Vec<i64> = items
            .iter()
            .filter_map(|i| i.eot.delay_after_speech_ms)
            .collect();
        Self {
            items: items.len(),
            ref_words,
            errors,
            wer: rate(errors, ref_words),
            avg_confidence: items.iter().map(|i| f64::from(i.confidence)).sum::<f64>() / n,
            avg_stt_ms: items.iter().map(|i| i.stt_ms as f64).sum::<f64>() / n,
            avg_eot_delay_ms: (!delays.is_empty())
                .then(|| delays.iter().sum::<i64>() as f64 / delays.len() as f64),
            cut_offs: items.iter().filter(|i| i.eot.cut_off).count(),
            failures: items.iter().filter(|i| i.error.is_some()).count(),
        }
    }
}

/// A complete run, as written by `--json` and read by `eval compare`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    /// Format version.
    pub version: u32,
    /// Set name.
    pub set: String,
    /// When the run started (RFC 3339, UTC).
    pub created: String,
    /// Configuration used.
    pub settings: Settings,
    /// Per-item results in manifest order.
    pub items: Vec<ItemResult>,
    /// Aggregate over all items.
    pub overall: Group,
}

impl Report {
    /// Assemble a report, computing the aggregates.
    pub fn new(set: &str, created: String, settings: Settings, items: Vec<ItemResult>) -> Self {
        let overall = Group::of(&items);
        Self {
            version: REPORT_VERSION,
            set: set.to_owned(),
            created,
            settings,
            items,
            overall,
        }
    }

    /// The `n` items with the highest WER (ties: more errors first), only those with errors.
    pub fn worst(&self, n: usize) -> Vec<&ItemResult> {
        let mut bad: Vec<&ItemResult> = self.items.iter().filter(|i| i.errors > 0).collect();
        bad.sort_by(|a, b| {
            b.wer
                .total_cmp(&a.wer)
                .then(b.errors.cmp(&a.errors))
                .then(a.id.cmp(&b.id))
        });
        bad.truncate(n);
        bad
    }

    /// Parse a report from JSON, refusing unknown future versions.
    pub fn from_json(text: &str) -> anyhow::Result<Self> {
        let report: Self = serde_json::from_str(text)?;
        if report.version > REPORT_VERSION {
            anyhow::bail!(
                "report version {} is newer than this Javis understands",
                report.version
            );
        }
        Ok(report)
    }
}

pub(super) fn pct(x: f64) -> String {
    format!("{:.1}%", x * 100.0)
}

/// `+960 ms`, or `never`.
pub(super) fn signed_ms(ms: Option<i64>) -> String {
    ms.map_or_else(|| "never".to_owned(), |v| format!("{v:+} ms"))
}

fn group_line(name: &str, g: &Group) -> String {
    let eot = g
        .avg_eot_delay_ms
        .map_or_else(|| "n/a".to_owned(), |v| format!("{v:.0} ms"));
    format!(
        "{name:<8} {n:>3} items {words:>4} words  WER {wer}  conf {conf:.2}  stt {stt:.0} ms  end-of-turn {eot}  cut off {cut}{fail}",
        n = g.items,
        words = g.ref_words,
        wer = pct(g.wer),
        conf = g.avg_confidence,
        stt = g.avg_stt_ms,
        cut = g.cut_offs,
        fail = if g.failures > 0 {
            format!("  FAILED {}", g.failures)
        } else {
            String::new()
        },
    )
}

/// The human-readable report: one line per item, totals, and the worst items.
pub fn format_report(report: &Report) -> String {
    let mut out = String::new();
    let s = &report.settings;
    let _ = writeln!(
        out,
        "Eval set `{}`  model {}  languages {:?}  beam {}  end silence {} ms\n",
        report.set, s.model, s.languages, s.beam_size, s.end_silence_ms
    );
    let _ = writeln!(
        out,
        "{:<3} {:>7}  {:<8} {:>5} {:>7} {:>9}  reference",
        "#", "WER", "language", "conf", "stt ms", "end-turn"
    );
    for (n, item) in report.items.iter().enumerate() {
        let detected = item.detected.clone().unwrap_or_else(|| "-".to_owned());
        let eot = match item.eot.delay_after_speech_ms {
            Some(ms) if item.eot.cut_off => format!("{ms:+}!cut"),
            Some(ms) => format!("{ms:+}"),
            None => "never".to_owned(),
        };
        let _ = writeln!(
            out,
            "{:<3} {:>7}  {:<8} {:>5.2} {:>7} {:>9}  {}",
            n + 1,
            pct(item.wer),
            detected,
            item.confidence,
            item.stt_ms,
            eot,
            item.text
        );
        if let Some(err) = &item.error {
            let _ = writeln!(out, "      failed: {err}");
        } else if item.errors > 0 {
            let _ = writeln!(out, "      heard:  {}", item.hypothesis);
        }
    }
    let _ = writeln!(out, "\nTotals");
    let _ = writeln!(out, "{}", group_line("all", &report.overall));
    let worst = report.worst(WORST_COUNT);
    if worst.is_empty() {
        let _ = writeln!(out, "\nNo word errors.");
    } else {
        let _ = writeln!(out, "\nWorst {}", worst.len());
        for item in worst {
            let _ = writeln!(
                out,
                "  {:>6} {}\n         heard: {}",
                pct(item.wer),
                item.text,
                item.hypothesis
            );
        }
    }
    let _ = writeln!(
        out,
        "\nEnd-of-turn is simulated from the recordings: ms after the last word; !cut = the speaker paused longer than the setting."
    );
    out
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub fn item(id: &str, lang: &str, errors: usize, words: usize) -> ItemResult {
        ItemResult {
            id: id.into(),
            text: format!("text {id}"),
            lang: lang.into(),
            hypothesis: format!("heard {id}"),
            ref_words: words,
            errors,
            wer: rate(errors, words),
            detected: Some(lang.into()),
            confidence: 0.9,
            stt_ms: 400,
            audio_ms: 2000,
            eot: Eot {
                delay_after_speech_ms: Some(960),
                delay_after_audio_ms: Some(760),
                cut_off: false,
            },
            error: None,
        }
    }

    pub fn settings() -> Settings {
        Settings {
            model: "m".into(),
            languages: vec!["en".into()],
            beam_size: 5,
            vocabulary: vec!["Nvidia".into()],
            end_silence_ms: 900,
            min_speech_ms: 250,
        }
    }

    pub fn sample() -> Report {
        Report::new(
            "default",
            "2026-11-27T10:00:00Z".into(),
            settings(),
            vec![
                item("a", "en", 0, 4),
                item("b", "en", 2, 4),
                item("c", "en", 3, 5),
                item("d", "en", 1, 5),
            ],
        )
    }

    #[test]
    fn totals_are_micro_averaged() {
        let r = sample();
        assert_eq!(r.overall.items, 4);
        assert_eq!(r.overall.errors, 6);
        assert_eq!(r.overall.ref_words, 18);
        assert!((r.overall.wer - 6.0 / 18.0).abs() < 1e-9);
        assert_eq!(r.overall.avg_eot_delay_ms, Some(960.0));
    }

    #[test]
    fn worst_lists_only_items_with_errors_highest_first() {
        let r = sample();
        let ids: Vec<_> = r.worst(2).iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["c", "b"]);
        assert_eq!(r.worst(10).len(), 3, "the error-free item is not listed");
    }

    #[test]
    fn an_empty_report_has_zero_totals() {
        let r = Report::new("s", "t".into(), settings(), vec![]);
        assert_eq!(r.overall.items, 0);
        assert_eq!(r.overall.wer, 0.0);
        assert_eq!(r.overall.avg_eot_delay_ms, None);
        assert!(format_report(&r).contains("No word errors"));
    }

    #[test]
    fn json_round_trip() {
        let r = sample();
        let json = serde_json::to_string_pretty(&r).unwrap();
        assert_eq!(Report::from_json(&json).unwrap(), r);
        assert!(Report::from_json(&json.replace("\"version\": 1", "\"version\": 9")).is_err());
    }

    #[test]
    fn the_text_report_shows_items_totals_and_the_worst() {
        let mut r = sample();
        r.items[1].eot.cut_off = true;
        r.items[1].eot.delay_after_speech_ms = Some(-300);
        let text = format_report(&r);
        assert!(text.contains("-300!cut"), "{text}");
        assert!(
            text.contains("Totals") && text.contains("Worst 3"),
            "{text}"
        );
        assert!(text.contains("heard:  heard c"), "{text}");
        assert!(text.contains("WER 33.3%"), "{text}");
    }
}
