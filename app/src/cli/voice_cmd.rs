//! `javis say` and `javis transcribe`: one-shot tests of the voice and the ears.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use javis_stt::TranscribeOptions;

use super::{Ctx, SayArgs, TranscribeArgs, join_words};
use crate::runtime::{load_stt, load_tts, open_player, stt_vocabulary};

/// Longest we wait for a spoken test phrase to finish playing beyond its own length.
const PLAYBACK_SLACK: Duration = Duration::from_secs(5);

/// `javis say`: speak text with the configured voice.
pub async fn say(ctx: &Ctx, args: SayArgs) -> Result<()> {
    let cfg = ctx.load_config()?;
    let text = join_words(&args.text);
    let models = javis_core::paths::models_dir()?;
    // No silent fallback here: this command exists to test the configured voice.
    let (tts, _) = load_tts(&cfg, &models, false)
        .await
        .map_err(|p| anyhow!(p.detail))?;
    let player = open_player(&cfg).await?;

    if let Some(lang) = &args.lang {
        // Start any slow backend (VieNeu) and wait for it, so this tests the real voice.
        eprintln!("waiting for the `{lang}` voice to be ready (first start takes ~25 s)...");
        let engine = tts.clone();
        let ready = tokio::task::spawn_blocking(move || {
            engine.warm();
            engine.await_ready(Duration::from_secs(120))
        })
        .await
        .context("voice warm-up task failed")?;
        if !ready {
            eprintln!("warning: the voice is not ready; the fallback voice will speak");
        }
    }

    let started = Instant::now();
    let engine = tts.clone();
    let speech = tokio::task::spawn_blocking(move || engine.synthesize(&text))
        .await
        .context("synthesis task failed")?
        .context("speech synthesis failed")?;
    let synth = started.elapsed();
    let secs = speech.samples.len() as f64 / f64::from(speech.sample_rate.max(1));
    eprintln!(
        "synthesized {secs:.1}s of audio in {} ms ({:.1}x real time)",
        synth.as_millis(),
        if synth.as_secs_f64() > 0.0 {
            secs / synth.as_secs_f64()
        } else {
            0.0
        }
    );
    player.enqueue(speech.samples, speech.sample_rate);
    let limit = Duration::from_secs_f64(secs) + PLAYBACK_SLACK;
    if tokio::time::timeout(limit, player.wait_idle())
        .await
        .is_err()
    {
        eprintln!("warning: playback did not finish in time");
    }
    Ok(())
}

/// `javis transcribe`: recognise a WAV file and print the transcript with timing.
pub async fn transcribe(ctx: &Ctx, args: TranscribeArgs) -> Result<()> {
    let cfg = ctx.load_config()?;
    let models = javis_core::paths::models_dir()?;
    let path = args.wav.clone();
    let samples = tokio::task::spawn_blocking(move || javis_audio::read_wav_16k_mono(&path))
        .await
        .context("WAV reading task failed")?
        .with_context(|| format!("could not read {}", args.wav.display()))?;
    let audio_secs = samples.len() as f64 / f64::from(javis_audio::STT_SAMPLE_RATE);

    let load_started = Instant::now();
    let stt = load_stt(&cfg, &models)
        .await
        .map_err(|p| anyhow!(p.detail))?;
    let load = load_started.elapsed();

    let opts = TranscribeOptions {
        languages: cfg.stt.languages.clone(),
        vocabulary: stt_vocabulary(&cfg, None),
        previous_text: None,
        beam_size: cfg.stt.beam_size,
        cancel: None,
    };
    let transcript = tokio::task::spawn_blocking(move || stt.transcribe(&samples, &opts))
        .await
        .context("transcription task failed")?
        .context("transcription failed")?;

    println!("{}", transcript.text);
    eprintln!(
        "language: {}  confidence: {:.2}  audio: {audio_secs:.1}s  model load: {} ms  transcription: {} ms",
        transcript.language.as_deref().unwrap_or("?"),
        transcript.confidence,
        load.as_millis(),
        transcript.elapsed.as_millis()
    );
    Ok(())
}
