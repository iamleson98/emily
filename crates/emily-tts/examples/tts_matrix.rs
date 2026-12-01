//! First-chunk latency matrix for a Kokoro bundle: load time, RSS after load, and synth time per
//! text and thread count. Usage: `tts_matrix <model_dir> <out_dir> [threads,comma,list]`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stdout)]

use std::path::Path;
use std::time::Instant;

use emily_tts::{KokoroTts, TextToSpeech};

const TEXTS: &[&str] = &[
    "Sure.",
    "It's 3:40 pm.",
    "The weather in Tokyo is sunny,",
    "Right now the weather in Tokyo is sunny and warm, with a light breeze coming in from the bay.",
    "The meeting with the design team is scheduled for tomorrow morning at nine, and it should last about an hour.",
    // Cuts of one reply at growing lengths: the cost of a long first chunk.
    "Honestly, I think that is a really good idea and",
    "Honestly, I think that is a really good idea, and I would start with the smaller project first",
    "Honestly, I think that is a really good idea, and I would start with the smaller project first because it gives you a quick win and some momentum before the",
    "Honestly, I think that is a really good idea, and I would start with the smaller project first because it gives you a quick win and some momentum before the bigger one, which will take a few weeks of steady work and probably a couple of surprises along the way.",
];

fn rss_mb() -> f64 {
    let pid = std::process::id().to_string();
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<f64>()
        .unwrap_or(0.0)
        / 1024.0
}

fn write_wav(path: &Path, samples: &[f32], rate: u32) {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(path, spec).unwrap();
    for s in samples {
        w.write_sample((s.clamp(-1.0, 1.0) * 32767.0) as i16)
            .unwrap();
    }
    w.finalize().unwrap();
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let dir = Path::new(&args[1]);
    let out = Path::new(&args[2]);
    let threads: Vec<u32> = args
        .get(3)
        .map_or("1,2,4,6,8", String::as_str)
        .split(',')
        .map(|t| t.parse().unwrap())
        .collect();
    let base = rss_mb();
    for (ti, &n) in threads.iter().enumerate() {
        let t = Instant::now();
        let tts = KokoroTts::load(dir, "af_heart", 1.0, n).unwrap();
        println!(
            "threads={n} load={:.2}s rss={:.0}MB (+{:.0}MB over start)",
            t.elapsed().as_secs_f32(),
            rss_mb(),
            rss_mb() - base
        );
        for (i, text) in TEXTS.iter().enumerate() {
            let mut times = Vec::new();
            let mut audio = 0.0;
            for run in 0..4 {
                let t = Instant::now();
                let sp = tts.synthesize(text).unwrap();
                let took = t.elapsed().as_secs_f32();
                audio = sp.samples.len() as f32 / sp.sample_rate as f32;
                // Run 0 is a warm-up (first call allocates); it is reported separately.
                times.push(took);
                if ti == 0 && run == 0 {
                    write_wav(&out.join(format!("s{i}.wav")), &sp.samples, sp.sample_rate);
                }
            }
            let warm = &times[1..];
            let avg = warm.iter().sum::<f32>() / warm.len() as f32;
            println!(
                "  {:3} chars audio={audio:.2}s first={:.2}s warm avg={avg:.2}s [{}] RTF={:.2}",
                text.len(),
                times[0],
                warm.iter()
                    .map(|x| format!("{x:.2}"))
                    .collect::<Vec<_>>()
                    .join(" "),
                avg / audio
            );
        }
        println!("  rss after synth={:.0}MB", rss_mb());
    }
}
