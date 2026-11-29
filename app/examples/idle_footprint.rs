#![allow(unsafe_code, clippy::expect_used, clippy::unwrap_used)]
#![cfg_attr(not(target_os = "macos"), allow(dead_code, unused_imports))]
//! Measures what the speech models cost in memory and time: loads the real recogniser and voice
//! (read-only, from the models directory), runs them, unloads them and reports the process's
//! physical footprint (`vmmap --summary`, the number Activity Monitor calls "Memory") at each
//! step, plus load and first-use latencies.
//!
//! ```text
//! cargo run --release -p emily --example idle_footprint            # both models, 3 cycles
//! cargo run --release -p emily --example idle_footprint -- stt     # only the recogniser
//! cargo run --release -p emily --example idle_footprint -- tts     # only the voice
//! ```

use std::process::Command;
use std::time::{Duration, Instant};

use emily_core::Config;
use emily_stt::{LazyStt, SpeechToText, TranscribeOptions};
use emily_tts::TextToSpeech;

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
}

/// Ask malloc to hand its free pages back to the OS; returns the bytes released.
#[cfg(target_os = "macos")]
fn relief() -> usize {
    // SAFETY: a null zone means "all zones"; the call only releases free pages.
    unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) }
}

/// The process's physical footprint in MB, from `vmmap --summary`.
fn footprint_mb() -> f64 {
    let pid = std::process::id().to_string();
    let out = Command::new("vmmap")
        .args(["--summary", &pid])
        .output()
        .expect("run vmmap");
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text
        .lines()
        .find(|l| l.starts_with("Physical footprint:"))
        .unwrap_or("Physical footprint: 0M");
    let value = line.split_whitespace().nth(2).unwrap_or("0M");
    let (num, unit) = value.split_at(value.len() - 1);
    let n: f64 = num.parse().unwrap_or(0.0);
    match unit {
        "K" => n / 1024.0,
        "G" => n * 1024.0,
        _ => n,
    }
}

fn report(what: &str) {
    println!("{what:<44} {:>8.0} MB", footprint_mb());
    if std::env::var_os("DUMP_REGIONS").is_some() {
        let pid = std::process::id().to_string();
        let out = Command::new("vmmap")
            .args(["--summary", &pid])
            .output()
            .expect("vmmap");
        for l in String::from_utf8_lossy(&out.stdout).lines() {
            if l.starts_with("MALLOC")
                || l.starts_with("VM_ALLOCATE")
                || l.starts_with("mapped file")
                || l.starts_with("REGION TYPE")
            {
                println!("      {l}");
            }
        }
    }
}

/// 24 kHz speech to 16 kHz (linear interpolation: good enough for a recogniser test).
fn to_16k(samples: &[f32], rate: u32) -> Vec<f32> {
    let ratio = f64::from(rate) / 16_000.0;
    let n = (samples.len() as f64 / ratio) as usize;
    (0..n)
        .map(|i| {
            let pos = i as f64 * ratio;
            let (a, frac) = (pos as usize, pos.fract() as f32);
            let b = (a + 1).min(samples.len() - 1);
            samples[a] * (1.0 - frac) + samples[b] * frac
        })
        .collect()
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("idle_footprint measures memory with macOS tools (vmmap); it only runs on macOS.");
}

#[cfg(target_os = "macos")]
fn main() {
    tracing_subscriber::fmt()
        .with_env_filter("emily=info,emily_core=info,emily_stt=info,emily_tts=info")
        .with_target(false)
        .init();
    let which = std::env::args().nth(1).unwrap_or_default();
    let (do_stt, do_tts) = (which != "tts", which != "stt");
    let cfg = Config::default();
    let models = emily_core::paths::models_dir().expect("models dir");

    report("process start (no models)");
    let stt_path = emily_stt::models::resolve_path(&cfg.stt.model, &models);
    let stt = do_stt.then(|| {
        LazyStt::new(&stt_path, cfg.stt.threads, cfg.stt.gpu, Duration::ZERO).expect("stt model")
    });
    let tts = do_tts.then(|| {
        emily_tts::from_config_lazy(&cfg.tts, &models, Duration::ZERO).expect("kokoro model")
    });
    report("holders built (nothing loaded yet)");

    let opts = TranscribeOptions {
        languages: vec!["en".into()],
        beam_size: 1,
        ..TranscribeOptions::default()
    };
    // Speech for the recogniser comes from the voice when it is under test.
    let mut clip: Option<Vec<f32>> = None;

    // The voice's idle timer is what unloads it here (the recogniser is unloaded explicitly).
    let unload_tts = |tts: &dyn TextToSpeech| {
        tts.set_idle_unload(Duration::from_millis(300));
        std::thread::sleep(Duration::from_millis(1500));
        tts.set_idle_unload(Duration::ZERO);
    };
    let use_tts = |tts: &dyn TextToSpeech, clip: &mut Option<Vec<f32>>| {
        // As in the app: loading starts when the conversation does, and the first sentence
        // waits for whatever is left of it.
        let t = Instant::now();
        tts.prewarm();
        let speech = tts
            .synthesize("Hello Emily, what is the weather like in Hanoi today?")
            .expect("synthesize");
        println!(
            "tts: first sentence {} ms after prewarm",
            t.elapsed().as_millis()
        );
        let t = Instant::now();
        tts.synthesize("It is warm and cloudy.")
            .expect("synthesize");
        println!("tts: next sentence (loaded) {} ms", t.elapsed().as_millis());
        clip.get_or_insert_with(|| to_16k(&speech.samples, speech.sample_rate));
    };
    let use_stt = |stt: &LazyStt, clip: &Option<Vec<f32>>| {
        let t = Instant::now();
        stt.load_now().expect("load whisper");
        println!("stt: load {} ms", t.elapsed().as_millis());
        let audio = clip.clone().unwrap_or_else(|| vec![0.0; 32_000]);
        let t = Instant::now();
        let first = stt.transcribe(&audio, &opts).expect("transcribe");
        let first_ms = t.elapsed().as_millis();
        let t = Instant::now();
        stt.transcribe(&audio, &opts).expect("transcribe");
        println!(
            "stt: first inference after load {first_ms} ms, second {} ms ({:?})",
            t.elapsed().as_millis(),
            first.text
        );
    };

    for cycle in 1..=3 {
        println!("--- cycle {cycle}");
        if let Some(tts) = &tts {
            use_tts(&**tts, &mut clip);
            report("tts loaded and used");
            unload_tts(&**tts);
            report("tts unloaded (idle timer), +1.5 s");
            let released = relief();
            report(&format!(
                "... after malloc pressure relief ({} MB freed)",
                released >> 20
            ));
            for wait in [3, 5] {
                std::thread::sleep(Duration::from_secs(wait));
                report(&format!(
                    "tts unloaded, +{} s",
                    if wait == 3 { 4.5 } else { 9.5 }
                ));
            }
        }
        if let Some(stt) = &stt {
            use_stt(stt, &clip);
            report("stt loaded and used");
            assert!(stt.model().unload_now(), "stt still in use?");
            std::thread::sleep(Duration::from_millis(1500));
            report("stt unloaded, +1.5 s");
            let released = relief();
            report(&format!(
                "... after malloc pressure relief ({} MB freed)",
                released >> 20
            ));
            std::thread::sleep(Duration::from_secs(5));
            report("stt unloaded, +6.5 s");
        }
        if let (Some(tts), Some(stt)) = (&tts, &stt) {
            // What a conversation does: both start loading together.
            let t = Instant::now();
            stt.prewarm();
            tts.prewarm();
            use_stt(stt, &clip);
            use_tts(&**tts, &mut clip);
            println!("both: ready {} ms after the wake", t.elapsed().as_millis());
            report("both loaded and used");
            stt.model().unload_now();
            unload_tts(&**tts);
            report("both unloaded, +1.5 s");
            std::thread::sleep(Duration::from_secs(8));
            report("both unloaded, +9.5 s");
        }
    }
}
