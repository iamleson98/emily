//! Run WAV files through the detector and print the keyword lines, detections, and the
//! real-time factor.
//!
//! `cargo run --release -p emily-wake --example probe -- [--phrase "hey emily"] [--sens 0.5]
//!  [--model DIR] a.wav b.wav ...`

use std::path::PathBuf;
use std::time::Instant;

use emily_wake::{Detector, TokenTable, Tuning, keyword_lines, models};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut phrase = "hey emily".to_owned();
    let mut sens = 0.5f32;
    let mut model: Option<PathBuf> = None;
    let mut lines_file: Option<PathBuf> = None;
    let (mut boost, mut thr): (Option<f32>, Option<f32>) = (None, None);
    let mut wavs = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--phrase" => phrase = args.next().ok_or("--phrase needs a value")?,
            "--sens" => sens = args.next().ok_or("--sens needs a value")?.parse()?,
            "--boost" => boost = Some(args.next().ok_or("--boost needs a value")?.parse()?),
            "--thr" => thr = Some(args.next().ok_or("--thr needs a value")?.parse()?),
            "--lines" => lines_file = Some(args.next().ok_or("--lines needs a value")?.into()),
            "--model" => model = Some(args.next().ok_or("--model needs a value")?.into()),
            _ => wavs.push(PathBuf::from(a)),
        }
    }
    let dir = match model {
        Some(d) => d,
        None => models::resolve_dir(models::KWS_EN, &emily_core::paths::models_dir()?),
    };
    let files = models::locate(&dir)?;
    println!("model: {}", files.encoder.display());
    let table = TokenTable::load(&files.tokens)?;
    let mut lines: Vec<String> = match &lines_file {
        Some(f) => std::fs::read_to_string(f)?
            .lines()
            .map(str::to_owned)
            .collect(),
        None => keyword_lines(&phrase, &table, sens),
    };
    // `--boost` / `--thr` override the numbers the sensitivity mapping put on every line.
    if boost.is_some() || thr.is_some() {
        let base = Tuning::from_sensitivity(sens);
        let (b, t) = (boost.unwrap_or(base.boost), thr.unwrap_or(base.threshold));
        for l in &mut lines {
            if let Some((pieces, rest)) = l.split_once(" :") {
                let label = rest.rsplit_once('@').map_or("", |(_, l)| l);
                *l = format!("{pieces} :{b} #{t} @{label}");
            }
        }
    }
    for line in &lines {
        println!("  keyword: {line}");
    }
    if lines_file.is_none() {
        for line in emily_wake::stop_keyword_lines(&phrase, &table, sens) {
            println!("  stop keyword: {line}");
        }
    }
    let mut det = if lines_file.is_some() || boost.is_some() || thr.is_some() {
        Detector::from_lines(&dir, &phrase, &lines, Tuning::from_sensitivity(sens))?
    } else {
        // Default path: the built-in wake lines plus the stop lines, as the live listener.
        Detector::new(&dir, &phrase, sens)?
    };
    for wav in &wavs {
        let samples = emily_audio::read_wav_16k_mono(wav)?;
        det.reset();
        let start = Instant::now();
        let hits = det.scan(&samples);
        let elapsed = start.elapsed().as_secs_f64();
        let secs = samples.len() as f64 / 16_000.0;
        // Where the voice actually ends (last 20 ms frame above 10 % of the peak frame level),
        // on the clock `scan` uses (0.5 s of lead silence), for judging `end_secs`.
        let frame_rms: Vec<f32> = samples
            .chunks(320)
            .map(|f| (f.iter().map(|s| s * s).sum::<f32>() / f.len() as f32).sqrt())
            .collect();
        let peak = frame_rms.iter().copied().fold(0.0f32, f32::max);
        let voice_end = frame_rms
            .iter()
            .rposition(|r| *r > 0.1 * peak)
            .map_or(0.0, |i| 0.5 + (i + 1) as f32 * 0.02);
        let times: Vec<String> = hits
            .iter()
            .map(|h| {
                format!(
                    "{:?} at {:.2}s (phrase end est. {:.2}s, voice ends {voice_end:.2}s)",
                    h.label, h.at_secs, h.end_secs
                )
            })
            .collect();
        println!(
            "{}: {:.1}s audio, {} detection(s) {:?}, {:.3}s CPU, RTF {:.4}",
            wav.display(),
            secs,
            hits.len(),
            times,
            elapsed,
            elapsed / secs
        );
    }
    Ok(())
}
