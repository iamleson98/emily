//! `javis eval compare A.json B.json`: what changed between two runs.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context, Result};

use super::report::{Group, ItemResult, Report, pct, signed_ms};

/// Load a report written by `javis eval run --json`.
pub fn load(path: &Path) -> Result<Report> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("could not read {}", path.display()))?;
    Report::from_json(&text).with_context(|| format!("{} is not an eval report", path.display()))
}

/// Percentage-point change `b - a`, such as `+2.5 pt`.
fn delta_pt(a: f64, b: f64) -> String {
    format!("{:+.1} pt", (b - a) * 100.0)
}

fn group_row(name: &str, a: &Group, b: &Group) -> String {
    let cmp = |x: Option<f64>, y: Option<f64>| match (x, y) {
        (Some(x), Some(y)) => format!("{x:.0} -> {y:.0} ms"),
        _ => "n/a".to_owned(),
    };
    format!(
        "{name:<5} WER {} -> {} ({})  stt {}  end-of-turn {}  cut off {} -> {}",
        pct(a.wer),
        pct(b.wer),
        delta_pt(a.wer, b.wer),
        cmp(Some(a.avg_stt_ms), Some(b.avg_stt_ms)),
        cmp(a.avg_eot_delay_ms, b.avg_eot_delay_ms),
        a.cut_offs,
        b.cut_offs,
    )
}

/// Differences between the two runs' settings, one line each.
fn settings_diff(a: &Report, b: &Report) -> Vec<String> {
    let (x, y) = (&a.settings, &b.settings);
    let mut out = Vec::new();
    if x.model != y.model {
        out.push(format!("model: {} -> {}", x.model, y.model));
    }
    if x.languages != y.languages {
        out.push(format!("languages: {:?} -> {:?}", x.languages, y.languages));
    }
    if x.beam_size != y.beam_size {
        out.push(format!("beam size: {} -> {}", x.beam_size, y.beam_size));
    }
    if x.vocabulary != y.vocabulary {
        out.push(format!(
            "vocabulary: {:?} -> {:?}",
            x.vocabulary, y.vocabulary
        ));
    }
    if x.end_silence_ms != y.end_silence_ms {
        out.push(format!(
            "end silence: {} -> {} ms",
            x.end_silence_ms, y.end_silence_ms
        ));
    }
    if x.min_speech_ms != y.min_speech_ms {
        out.push(format!(
            "min speech: {} -> {} ms",
            x.min_speech_ms, y.min_speech_ms
        ));
    }
    out
}

/// Compare run `a` (before) with run `b` (after). Items are matched by prompt id; only items
/// present in both count towards the per-item changes, but the totals are each run's own.
pub fn format_comparison(a: &Report, b: &Report) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "A: set `{}` at {}", a.set, a.created);
    let _ = writeln!(out, "B: set `{}` at {}", b.set, b.created);
    let diff = settings_diff(a, b);
    if diff.is_empty() {
        let _ = writeln!(out, "Settings: identical");
    } else {
        let _ = writeln!(out, "Settings changed:");
        for line in &diff {
            let _ = writeln!(out, "  {line}");
        }
    }

    let _ = writeln!(out, "\nTotals (A -> B)");
    let _ = writeln!(out, "{}", group_row("all", &a.overall, &b.overall));

    let before: BTreeMap<&str, &ItemResult> = a.items.iter().map(|i| (i.id.as_str(), i)).collect();
    let mut changed = Vec::new();
    let (mut better, mut worse, mut same) = (0, 0, 0);
    let mut only_b = Vec::new();
    for item in &b.items {
        let Some(old) = before.get(item.id.as_str()) else {
            only_b.push(item);
            continue;
        };
        if item.errors < old.errors {
            better += 1;
        } else if item.errors > old.errors {
            worse += 1;
        } else {
            same += 1;
        }
        if item.hypothesis != old.hypothesis || item.errors != old.errors {
            changed.push((*old, item));
        }
    }
    let after_ids: Vec<&str> = b.items.iter().map(|i| i.id.as_str()).collect();
    let only_a: Vec<&&ItemResult> = before
        .iter()
        .filter(|(id, _)| !after_ids.contains(id))
        .map(|(_, i)| i)
        .collect();

    let _ = writeln!(
        out,
        "\nPer item: {better} better, {worse} worse, {same} same word errors"
    );
    changed.sort_by(|(oa, na), (ob, nb)| {
        (nb.wer - ob.wer)
            .total_cmp(&(na.wer - oa.wer))
            .then(na.id.cmp(&nb.id))
    });
    for (old, new) in &changed {
        let _ = writeln!(
            out,
            "  {:>6} -> {:>6} ({})  {}",
            pct(old.wer),
            pct(new.wer),
            delta_pt(old.wer, new.wer),
            new.text
        );
        if old.hypothesis != new.hypothesis {
            let _ = writeln!(out, "      A heard: {}", old.hypothesis);
            let _ = writeln!(out, "      B heard: {}", new.hypothesis);
        }
        if old.eot.delay_after_speech_ms != new.eot.delay_after_speech_ms {
            let _ = writeln!(
                out,
                "      end-of-turn: {} -> {}",
                signed_ms(old.eot.delay_after_speech_ms),
                signed_ms(new.eot.delay_after_speech_ms)
            );
        }
    }
    if !only_a.is_empty() || !only_b.is_empty() {
        let _ = writeln!(
            out,
            "\nNot in both runs: {} only in A, {} only in B",
            only_a.len(),
            only_b.len()
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::report::tests::{item, sample, settings};

    #[test]
    fn identical_runs_show_no_change() {
        let a = sample();
        let text = format_comparison(&a, &a.clone());
        assert!(text.contains("Settings: identical"), "{text}");
        assert!(text.contains("0 better, 0 worse, 4 same"), "{text}");
        assert!(text.contains("+0.0 pt"), "{text}");
    }

    #[test]
    fn improvements_regressions_and_settings_changes_are_called_out() {
        let a = sample();
        let mut items = a.items.clone();
        items[1] = item("b", "en", 0, 4); // fixed
        items[2] = item("c", "en", 4, 5); // regressed
        items[2].hypothesis = "something else".into();
        let mut s = settings();
        s.beam_size = 1;
        s.vocabulary.push("Emily".into());
        let b = Report::new("default", "2026-11-28T09:00:00Z".into(), s, items);
        let text = format_comparison(&a, &b);
        assert!(text.contains("beam size: 5 -> 1"), "{text}");
        assert!(text.contains("vocabulary:"), "{text}");
        assert!(text.contains("1 better, 1 worse, 2 same"), "{text}");
        assert!(
            text.contains("WER 33.3% -> 33.3%") || text.contains("WER 33.3%"),
            "{text}"
        );
        assert!(text.contains("B heard: something else"), "{text}");
        assert!(text.contains("-50.0 pt"), "{text}");
        assert!(text.contains("+20.0 pt"), "{text}");
        // The biggest regression is listed before the biggest improvement.
        assert!(
            text.find("+20.0 pt").unwrap() < text.find("-50.0 pt").unwrap(),
            "{text}"
        );
    }

    #[test]
    fn items_missing_from_one_run_are_counted_not_compared() {
        let a = sample();
        let b = Report::new(
            "default",
            "t".into(),
            settings(),
            vec![a.items[0].clone(), item("z", "en", 1, 2)],
        );
        let text = format_comparison(&a, &b);
        assert!(text.contains("3 only in A, 1 only in B"), "{text}");
    }

    #[test]
    fn loading_reports_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.json");
        let a = sample();
        std::fs::write(&path, serde_json::to_string(&a).unwrap()).unwrap();
        assert_eq!(load(&path).unwrap(), a);
        std::fs::write(&path, "[]").unwrap();
        assert!(load(&path).is_err());
        assert!(load(&dir.path().join("missing.json")).is_err());
    }
}
