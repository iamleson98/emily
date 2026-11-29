//! Measures the MiniLM embedder: load time, physical footprint (via `vmmap`) while loaded and
//! after drop, query latency and bulk passage embedding.
//!
//! `cargo run --release -p emily-memory --features embeddings --example minilm_bench`
//!
//! macOS only (`vmmap` and the malloc zone API); elsewhere it just says so.
#![allow(clippy::unwrap_used, clippy::expect_used, unsafe_code)]
#![cfg_attr(not(target_os = "macos"), allow(dead_code, unused_imports))]

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("minilm_bench measures memory with macOS tools (vmmap); it only runs on macOS.");
}

use std::time::Instant;

use emily_memory::embed::{EmbedKind, Embedder};
use emily_memory::eval::Fixture;
use emily_memory::minilm::MODEL_ID;
use emily_memory::minilm::MiniLmEmbedder;

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
}

/// "Physical footprint" of this process in MB, from `vmmap -summary`.
fn footprint_mb() -> f64 {
    let out = std::process::Command::new("vmmap")
        .args(["-summary", &std::process::id().to_string()])
        .output()
        .expect("vmmap");
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text
        .lines()
        .find(|l| l.starts_with("Physical footprint:"))
        .unwrap_or("Physical footprint: 0M");
    if std::env::var_os("VMMAP").is_some() {
        println!(
            "{}",
            text.lines()
                .filter(|l| l.contains("MALLOC")
                    || l.contains("Physical")
                    || l.contains("REGION TYPE")
                    || l.contains("mapped file")
                    || l.contains("TOTAL"))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
    let v = line.split(':').nth(1).unwrap_or("0M").trim();
    let (num, unit) = v.split_at(v.len() - 1);
    let n: f64 = num.trim().parse().unwrap_or(0.0);
    match unit {
        "K" => n / 1024.0,
        "G" => n * 1024.0,
        _ => n,
    }
}

fn pct(sorted: &[f64], p: f64) -> f64 {
    sorted[((sorted.len() as f64 * p).ceil() as usize).clamp(1, sorted.len()) - 1]
}

#[cfg(target_os = "macos")]
fn main() {
    let models = emily_core::paths::models_dir().unwrap();
    let dir = models.join(MODEL_ID);
    let base = footprint_mb();
    println!("baseline footprint: {base:.1} MB");

    let t = Instant::now();
    let e = MiniLmEmbedder::load(&dir).expect("load");
    println!("load time: {:.0} ms", t.elapsed().as_secs_f64() * 1e3);
    let warm = Instant::now();
    e.embed(&["warm up"], EmbedKind::Query).unwrap();
    println!(
        "first embed (warm-up): {:.1} ms",
        warm.elapsed().as_secs_f64() * 1e3
    );
    let loaded = footprint_mb();
    println!("footprint loaded: {loaded:.1} MB (+{:.1})", loaded - base);

    let fx = Fixture::builtin();
    let queries: Vec<&str> = fx.queries.iter().map(|q| q.query.as_str()).collect();
    let mut lat = Vec::new();
    for round in 0..8 {
        for q in &queries {
            let t = Instant::now();
            e.embed(&[q], EmbedKind::Query).unwrap();
            if round > 0 {
                lat.push(t.elapsed().as_secs_f64() * 1e3);
            }
        }
    }
    lat.sort_by(f64::total_cmp);
    println!(
        "query embed latency over {} calls: p50 {:.1} ms, p95 {:.1} ms, max {:.1} ms",
        lat.len(),
        pct(&lat, 0.5),
        pct(&lat, 0.95),
        lat.last().unwrap()
    );

    // 1,000 realistic memories: the fixture texts with distinguishing suffixes.
    let texts: Vec<String> = (0..1000)
        .map(|i| {
            let m = &fx.memories[i % fx.memories.len()];
            format!("{}. {} (note {i})", m.title, m.content)
        })
        .collect();
    let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
    let t = Instant::now();
    let mut n = 0;
    for chunk in refs.chunks(16) {
        n += e.embed(chunk, EmbedKind::Passage).unwrap().len();
    }
    println!(
        "embed {n} memories (batches of 16): {:.2} s",
        t.elapsed().as_secs_f64()
    );
    println!(
        "footprint after bulk embed: {:.1} MB (+{:.1})",
        footprint_mb(),
        footprint_mb() - base
    );

    drop(e);
    let after = footprint_mb();
    println!("footprint after drop: {after:.1} MB (+{:.1})", after - base);
    std::thread::sleep(std::time::Duration::from_secs(5));
    println!("footprint 5 s after drop: {:.1} MB", footprint_mb());
    // Is the retained memory reusable? Allocate and touch 150 MB now.
    let mut hog = vec![0u8; 150 << 20];
    for i in (0..hog.len()).step_by(4096) {
        hog[i] = 1;
    }
    println!(
        "footprint after allocating+touching 150 MB: {:.1} MB",
        footprint_mb()
    );
    drop(hog);
    // SAFETY: documented libmalloc call; zone null = all zones, goal 0 = release everything free.
    let freed = unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) };
    let relieved = footprint_mb();
    println!(
        "after malloc_zone_pressure_relief (freed {:.1} MB): {relieved:.1} MB (+{:.1})",
        freed as f64 / 1048576.0,
        relieved - base
    );
}
