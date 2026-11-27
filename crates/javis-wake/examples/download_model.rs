//! Download the wake-word model into the Javis models directory.
//!
//! `cargo run --release -p javis-wake --example download_model`

use std::io::Write;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let models_dir = javis_core::paths::models_dir()?;
    let info =
        javis_wake::models::find(javis_wake::models::KWS_EN).ok_or("kws-en not in catalog")?;
    println!("{} -> {}", info.url, models_dir.join(info.id).display());
    let dir = javis_wake::models::download(info, &models_dir, |done, total| {
        print!(
            "\r{:>5.1}%  ({done}/{total} bytes)",
            done as f64 * 100.0 / total.max(1) as f64
        );
        let _ = std::io::stdout().flush();
    })
    .await?;
    println!("\ninstalled: {}", dir.display());
    let files = javis_wake::models::locate(&dir)?;
    println!(
        "encoder: {}\ndecoder: {}\njoiner:  {}\ntokens:  {}",
        files.encoder.display(),
        files.decoder.display(),
        files.joiner.display(),
        files.tokens.display()
    );
    Ok(())
}
