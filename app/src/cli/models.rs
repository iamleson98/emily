//! `emily models`: list and download speech models.

use std::path::Path;

use anyhow::{Context, Result, bail};
use emily_core::Config;
use emily_core::config::{AssistantMode, TtsBackend};
use indicatif::{ProgressBar, ProgressStyle};

use super::{Ctx, ModelsCmd};

/// Which engine a catalog entry belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelKind {
    /// Whisper speech recognition.
    Stt,
    /// Kokoro speech synthesis.
    Tts,
    /// The "Hey Emily" keyword spotter.
    Wake,
    /// Sentence embeddings for semantic memory search.
    Embed,
}

impl ModelKind {
    fn label(self) -> &'static str {
        match self {
            Self::Stt => "stt",
            Self::Tts => "tts",
            Self::Wake => "wake",
            Self::Embed => "embed",
        }
    }
}

/// A catalog entry from either crate.
#[derive(Debug, Clone, Copy)]
pub struct Entry {
    /// Engine.
    pub kind: ModelKind,
    /// Catalog id.
    pub id: &'static str,
    /// Download size in bytes.
    pub size_bytes: u64,
    /// One-line description.
    pub description: &'static str,
}

/// All downloadable models: speech recognition, synthesis, the wake word, then the memory
/// embedding model.
pub fn catalog() -> Vec<Entry> {
    let stt = emily_stt::models::catalog().iter().map(|m| Entry {
        kind: ModelKind::Stt,
        id: m.id,
        size_bytes: m.size_bytes,
        description: m.description,
    });
    let tts = emily_tts::models::catalog().iter().map(|m| Entry {
        kind: ModelKind::Tts,
        id: m.id,
        size_bytes: m.size_bytes,
        description: m.description,
    });
    let wake = emily_wake::models::catalog().iter().map(|m| Entry {
        kind: ModelKind::Wake,
        id: m.id,
        size_bytes: m.size_bytes,
        description: m.description,
    });
    let embed = std::iter::once(Entry {
        kind: ModelKind::Embed,
        id: emily_memory::minilm::MODEL_ID,
        size_bytes: emily_memory::minilm::total_size(),
        description: emily_memory::minilm::DESCRIPTION,
    });
    // VOICEVOX (Japanese voice): only where VOICEVOX publishes a build.
    let voicevox = (emily_tts::voicevox::install::build().is_some()).then(|| Entry {
        kind: ModelKind::Tts,
        id: emily_tts::voicevox::install::ID,
        size_bytes: emily_tts::voicevox::install::total_size(),
        description: emily_tts::voicevox::install::DESCRIPTION,
    });
    stt.chain(tts)
        .chain(voicevox)
        .chain(wake)
        .chain(embed)
        .collect()
}

/// Is the catalog entry fully present under `models_dir`?
pub fn is_installed(entry: &Entry, models_dir: &Path) -> bool {
    match entry.kind {
        ModelKind::Stt => emily_stt::models::find(entry.id).is_some_and(|info| {
            std::fs::metadata(models_dir.join(info.file)).is_ok_and(|m| m.len() == info.size_bytes)
        }),
        ModelKind::Tts if entry.id == emily_tts::voicevox::install::ID => {
            emily_tts::voicevox::install::is_installed(models_dir)
        }
        ModelKind::Tts => emily_tts::models::find(entry.id).is_some_and(|info| {
            emily_tts::models::missing_files(info, &models_dir.join(info.id)).is_empty()
        }),
        ModelKind::Wake => emily_wake::models::find(entry.id).is_some_and(|info| {
            emily_wake::models::missing_files(info, &models_dir.join(info.id)).is_empty()
        }),
        ModelKind::Embed => {
            emily_memory::minilm::missing_files(&models_dir.join(entry.id)).is_empty()
        }
    }
}

/// Human-readable size such as `574 MB` or `1.6 GB`.
pub fn human_size(bytes: u64) -> String {
    const MB: f64 = 1_000_000.0;
    let b = bytes as f64;
    if b >= 1000.0 * MB {
        format!("{:.1} GB", b / (1000.0 * MB))
    } else {
        format!("{:.0} MB", b / MB)
    }
}

/// Run a `models` subcommand.
pub async fn run(cmd: ModelsCmd, ctx: &Ctx) -> Result<()> {
    let cfg = ctx.load_config()?;
    let dir = emily_core::paths::models_dir()?;
    match cmd {
        ModelsCmd::List => {
            list(&cfg, &dir);
            Ok(())
        }
        ModelsCmd::Download { ids } => {
            let ids = if ids.is_empty() {
                default_ids(&cfg)
            } else {
                ids
            };
            download_all(&ids, &dir).await
        }
    }
}

/// The models the current config needs: the speech model, for the Kokoro backend the voice,
/// VOICEVOX (the default Japanese voice) where it has a build, and unless Emily is switched off the wake-word model (17 MB; it is also fetched on demand when
/// the wake word is switched on).
pub fn default_ids(cfg: &Config) -> Vec<String> {
    let mut ids = Vec::new();
    if emily_stt::models::find(&cfg.stt.model).is_some() {
        ids.push(cfg.stt.model.clone());
    }
    if cfg.tts.backend == TtsBackend::Kokoro
        && emily_tts::models::find(&cfg.tts.kokoro_model).is_some()
    {
        ids.push(cfg.tts.kokoro_model.clone());
    }
    let uses_voicevox = cfg.tts.backend == TtsBackend::Voicevox
        || cfg
            .tts
            .voices
            .values()
            .any(|v| v.trim_start().to_ascii_lowercase().starts_with("voicevox:"));
    if uses_voicevox && emily_tts::voicevox::install::build().is_some() {
        ids.push(emily_tts::voicevox::install::ID.to_owned());
    }
    if cfg.assistant.mode != AssistantMode::Off {
        ids.push(emily_wake::models::KWS_EN.to_owned());
    }
    ids
}

fn list(cfg: &Config, dir: &Path) {
    println!("Models directory: {}\n", dir.display());
    println!(
        "{:<22} {:<5} {:>8}  {:<10} DESCRIPTION",
        "ID", "KIND", "SIZE", "STATUS"
    );
    for entry in catalog() {
        let status = if is_installed(&entry, dir) {
            "installed"
        } else {
            "missing"
        };
        let in_use = match entry.kind {
            ModelKind::Stt => cfg.stt.model == entry.id,
            ModelKind::Tts if entry.id == emily_tts::voicevox::install::ID => {
                default_ids(cfg).iter().any(|id| id == entry.id)
            }
            ModelKind::Tts => {
                cfg.tts.backend == TtsBackend::Kokoro && cfg.tts.kokoro_model == entry.id
            }
            ModelKind::Wake => cfg.assistant.mode != AssistantMode::Off,
            ModelKind::Embed => false, // optional; not part of the default download
        };
        println!(
            "{:<22} {:<5} {:>8}  {:<10} {}{}",
            entry.id,
            entry.kind.label(),
            human_size(entry.size_bytes),
            status,
            entry.description,
            if in_use { "  [configured]" } else { "" }
        );
    }
    println!("\nDownload with `emily models download [ID]...` (no ID = the configured models).");
}

fn progress_bar(label: &str, total: u64) -> ProgressBar {
    let bar = ProgressBar::new(total);
    let style = ProgressStyle::with_template(
        "{msg:<22} [{bar:30.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec}, eta {eta})",
    )
    .map(|s| s.progress_chars("=> "))
    .unwrap_or_else(|_| ProgressStyle::default_bar());
    bar.set_style(style);
    bar.set_message(label.to_owned());
    bar
}

/// Download one catalog entry, reporting `progress(done, total)` in bytes. Already-complete
/// models report full progress at once. Returns where the model is. (The terminal and the Setup
/// window both use this.)
pub async fn download_with(
    id: &str,
    dir: &Path,
    mut progress: impl FnMut(u64, u64),
) -> Result<std::path::PathBuf> {
    let context = || format!("downloading {id}");
    if let Some(info) = emily_stt::models::find(id) {
        emily_stt::models::download(info, dir, &mut progress)
            .await
            .with_context(context)
    } else if id == emily_tts::voicevox::install::ID {
        emily_tts::voicevox::install::download(dir, &mut progress)
            .await
            .with_context(context)
    } else if let Some(info) = emily_tts::models::find(id) {
        emily_tts::models::download(info, dir, &mut progress)
            .await
            .with_context(context)
    } else if let Some(info) = emily_wake::models::find(id) {
        emily_wake::models::download(info, dir, &mut progress)
            .await
            .with_context(context)
    } else if id == emily_memory::minilm::MODEL_ID {
        emily_memory::minilm::download(dir, &mut progress)
            .await
            .with_context(context)
    } else {
        let known: Vec<&str> = catalog().iter().map(|e| e.id).collect();
        bail!("unknown model `{id}`; available: {}", known.join(", "))
    }
}

/// The size of a catalog entry in bytes (0 when unknown).
pub fn size_of(id: &str) -> u64 {
    catalog()
        .iter()
        .find(|e| e.id == id)
        .map_or(0, |e| e.size_bytes)
}

/// Download one catalog entry with a progress bar. Already-complete models are skipped.
pub async fn download_one(id: &str, dir: &Path) -> Result<()> {
    let bar = progress_bar(id, size_of(id));
    let result = download_with(id, dir, |done, total| {
        bar.set_length(total);
        bar.set_position(done);
    })
    .await;
    match result {
        Ok(path) => {
            bar.finish_with_message(format!("{id} ready"));
            println!("  {}", path.display());
            Ok(())
        }
        Err(e) => {
            bar.abandon();
            Err(e)
        }
    }
}

/// Download several models in order, stopping at the first failure.
pub async fn download_all(ids: &[String], dir: &Path) -> Result<()> {
    if ids.is_empty() {
        println!(
            "Nothing to download: the configured models are custom files, not catalog entries."
        );
        return Ok(());
    }
    for id in ids {
        download_one(id, dir).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_lists_both_engines() {
        let entries = catalog();
        assert!(
            entries
                .iter()
                .any(|e| e.kind == ModelKind::Stt && e.id == "large-v3-turbo-q5_0")
        );
        assert!(
            entries
                .iter()
                .any(|e| e.kind == ModelKind::Tts && e.id == "kokoro-multi-lang")
        );
        assert!(
            entries
                .iter()
                .any(|e| e.kind == ModelKind::Wake && e.id == "kws-en")
        );
        assert!(
            entries
                .iter()
                .any(|e| e.kind == ModelKind::Embed && e.id == "all-MiniLM-L6-v2")
        );
    }

    #[test]
    fn voicevox_is_listed_where_it_has_a_build() {
        let entry = catalog().into_iter().find(|e| e.id == "voicevox");
        assert_eq!(
            entry.is_some(),
            emily_tts::voicevox::install::build().is_some()
        );
        if let Some(e) = entry {
            assert_eq!(e.kind, ModelKind::Tts);
            assert!(e.size_bytes > 80_000_000 && e.size_bytes < 100_000_000);
            let dir = tempfile::tempdir().expect("tempdir");
            assert!(!is_installed(&e, dir.path()));
        }
    }

    #[test]
    fn sizes_are_readable() {
        assert_eq!(human_size(574_041_195), "574 MB");
        assert_eq!(human_size(1_624_555_275), "1.6 GB");
    }

    #[test]
    fn defaults_follow_config() {
        let mut cfg = Config::default();
        let has_voicevox = emily_tts::voicevox::install::build().is_some();
        let expected = |head: &[&str], tail: &[&str]| -> Vec<String> {
            let mut ids: Vec<String> = head.iter().map(|s| (*s).to_owned()).collect();
            if has_voicevox {
                ids.push("voicevox".into());
            }
            ids.extend(tail.iter().map(|s| (*s).to_owned()));
            ids
        };
        assert_eq!(
            default_ids(&cfg),
            expected(
                &[
                    "large-v3-turbo-q5_0",
                    emily_core::config::default_kokoro_model()
                ],
                &["kws-en"]
            ),
            "the default Japanese voice is VOICEVOX"
        );
        cfg.tts.backend = TtsBackend::System;
        assert_eq!(
            default_ids(&cfg),
            expected(&["large-v3-turbo-q5_0"], &["kws-en"])
        );
        cfg.tts.voices.insert("ja".into(), "system:Kyoko".into());
        assert_eq!(default_ids(&cfg), vec!["large-v3-turbo-q5_0", "kws-en"]);
        cfg.stt.model = "/some/custom.bin".into();
        assert_eq!(default_ids(&cfg), vec!["kws-en"]);
        cfg.assistant.mode = AssistantMode::Click;
        assert_eq!(
            default_ids(&cfg),
            vec!["kws-en"],
            "click mode can be switched to wake later"
        );
        cfg.assistant.mode = AssistantMode::Off;
        assert!(default_ids(&cfg).is_empty());
    }

    #[test]
    fn empty_directory_has_nothing_installed() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(catalog().iter().all(|e| !is_installed(e, dir.path())));
    }
}
