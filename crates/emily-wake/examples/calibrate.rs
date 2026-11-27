//! Try wake-word calibration on WAV files: print what the model hears in each, the calibrated
//! lines, and whether the detector fires on every clip before and after adding them.
//!
//! `cargo run --release -p emily-wake --example calibrate -- [--phrase "hey emily"] [--sens 0.5]
//!  [--model DIR] a.wav b.wav ...`

use std::path::PathBuf;

use emily_wake::{Detector, calibrate, models, transcribe};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut phrase = "hey emily".to_owned();
    let mut sens = 0.5f32;
    let mut model: Option<PathBuf> = None;
    let mut wavs = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--phrase" => phrase = args.next().ok_or("--phrase needs a value")?,
            "--sens" => sens = args.next().ok_or("--sens needs a value")?.parse()?,
            "--model" => model = Some(args.next().ok_or("--model needs a value")?.into()),
            _ => wavs.push(PathBuf::from(a)),
        }
    }
    let dir = match model {
        Some(d) => d,
        None => models::resolve_dir(models::KWS_EN, &emily_core::paths::models_dir()?),
    };
    let clips: Vec<Vec<f32>> = wavs
        .iter()
        .map(|w| emily_audio::read_wav_16k_mono(w))
        .collect::<Result<_, _>>()?;
    for (w, c) in wavs.iter().zip(&clips) {
        println!("{}: hears {}", w.display(), transcribe(c, &dir)?);
    }
    let lines = calibrate(&clips, &dir, &phrase)?;
    println!("calibrated lines: {lines:?}");
    let fires = |det: &mut Detector| -> Vec<bool> {
        clips
            .iter()
            .map(|c| {
                det.reset();
                !det.scan(c).is_empty()
            })
            .collect()
    };
    let mut before = Detector::new(&dir, &phrase, sens)?;
    let mut after = Detector::with_extra(&dir, &phrase, sens, &lines)?;
    println!("fires before: {:?}", fires(&mut before));
    println!("fires after:  {:?}", fires(&mut after));
    Ok(())
}
