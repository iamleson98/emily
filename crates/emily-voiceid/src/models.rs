//! The speaker-embedding model: where it lives and how it is downloaded.
//!
//! One ONNX file (3D-Speaker CAM++, English/VoxCeleb, 16 kHz, 29.6 MB) in
//! `models_dir/speaker-campplus-en/`. A download goes to `<file>.part`, is resumed when
//! possible, and is only renamed into place after its size and SHA-256 are right.

use std::path::{Path, PathBuf};
use std::time::Duration;

use futures::StreamExt;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::error::VoiceIdError;

/// What a downloadable model file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelInfo {
    /// Folder name inside the models folder.
    pub dir: &'static str,
    /// File name inside that folder.
    pub file: &'static str,
    /// Download URL.
    pub url: &'static str,
    /// Exact size in bytes.
    pub size_bytes: u64,
    /// Expected SHA-256, lower-case hex.
    pub sha256: &'static str,
}

/// The speaker model Emily uses.
pub const MODEL: ModelInfo = ModelInfo {
    dir: "speaker-campplus-en",
    file: "3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx",
    url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-recongition-models/3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx",
    size_bytes: 29_596_979,
    sha256: "98daf9bcf1c8abf3db374fec4c27a5eda7c58705bb3f180d057b085a72a88bb5",
};

/// Name stored in a voice profile, so a profile is never used with a different model.
pub const MODEL_ID: &str = "3dspeaker-campplus-sv-en-voxceleb-16k";

/// Where the model file should be inside `models_dir`.
pub fn model_path_in(models_dir: &Path) -> PathBuf {
    models_dir.join(MODEL.dir).join(MODEL.file)
}

/// Where the model file should be (the default models folder).
pub fn model_path() -> Result<PathBuf, VoiceIdError> {
    Ok(model_path_in(&emily_core::paths::models_dir()?))
}

/// Is a file of the right size at `path`? (The checksum is only checked when downloading.)
pub(crate) fn has_right_size(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == MODEL.size_bytes)
}

/// Is the model installed in the default models folder?
pub fn is_installed() -> bool {
    model_path().is_ok_and(|p| has_right_size(&p))
}

/// Make sure the model is in `models_dir`, downloading it if it is not. `progress(done, total)`
/// reports bytes. Returns the model path.
pub async fn ensure_model(
    models_dir: &Path,
    progress: impl FnMut(u64, u64),
) -> Result<PathBuf, VoiceIdError> {
    ensure_model_from(&MODEL, models_dir, progress).await
}

/// [`ensure_model`] for any [`ModelInfo`] (tests point it at a local server).
pub async fn ensure_model_from(
    info: &ModelInfo,
    models_dir: &Path,
    mut progress: impl FnMut(u64, u64),
) -> Result<PathBuf, VoiceIdError> {
    let dest = models_dir.join(info.dir).join(info.file);
    if std::fs::metadata(&dest).is_ok_and(|m| m.is_file() && m.len() == info.size_bytes) {
        progress(info.size_bytes, info.size_bytes);
        return Ok(dest);
    }
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(VoiceIdError::io(parent))?;
    }
    download_file(info, &dest, &mut progress).await?;
    Ok(dest)
}

/// Does `Content-Range: bytes <start>-...` begin at `start`?
fn range_starts_at(header: Option<&str>, start: u64) -> bool {
    header
        .and_then(|h| h.strip_prefix("bytes "))
        .and_then(|h| h.split('-').next())
        .and_then(|s| s.trim().parse::<u64>().ok())
        == Some(start)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// SHA-256 of a file, lower-case hex.
fn sha256_file(path: &Path) -> Result<String, VoiceIdError> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).map_err(VoiceIdError::io(path))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = file.read(&mut buf).map_err(VoiceIdError::io(path))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex(&hasher.finalize()))
}

/// Stream `info.url` to `dest` via `dest.part`, resuming and verifying size and checksum.
async fn download_file(
    info: &ModelInfo,
    dest: &Path,
    progress: &mut impl FnMut(u64, u64),
) -> Result<(), VoiceIdError> {
    let expected = info.size_bytes;
    let mut part_name = dest.as_os_str().to_owned();
    part_name.push(".part");
    let part = PathBuf::from(part_name);

    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(60))
        .user_agent(concat!("emily/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| VoiceIdError::Http(e.to_string()))?;

    let mut existing = tokio::fs::metadata(&part)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    if existing > expected {
        tokio::fs::remove_file(&part)
            .await
            .map_err(VoiceIdError::io(&part))?;
        existing = 0;
    }

    let mut retried = false;
    let (mut out, resp) = loop {
        let mut req = client.get(info.url);
        if existing > 0 {
            req = req.header(reqwest::header::RANGE, format!("bytes={existing}-"));
        }
        let resp = req
            .send()
            .await
            .map_err(|e| VoiceIdError::Http(e.to_string()))?;
        let status = resp.status();
        let content_range = resp
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok());
        if status == reqwest::StatusCode::PARTIAL_CONTENT
            && range_starts_at(content_range, existing)
        {
            tracing::info!(existing, "resuming download");
            let f = tokio::fs::OpenOptions::new()
                .append(true)
                .open(&part)
                .await
                .map_err(VoiceIdError::io(&part))?;
            break (f, resp);
        }
        if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && !retried {
            retried = true;
            existing = 0;
            let _ = tokio::fs::remove_file(&part).await;
            continue;
        }
        if status == reqwest::StatusCode::OK {
            existing = 0;
            let f = tokio::fs::File::create(&part)
                .await
                .map_err(VoiceIdError::io(&part))?;
            break (f, resp);
        }
        return Err(VoiceIdError::Http(format!(
            "{} returned HTTP {status}",
            info.url
        )));
    };

    let mut downloaded = existing;
    progress(downloaded, expected);
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| VoiceIdError::Http(e.to_string()))?;
        out.write_all(&chunk)
            .await
            .map_err(VoiceIdError::io(&part))?;
        downloaded += chunk.len() as u64;
        progress(downloaded.min(expected), expected);
    }
    out.flush().await.map_err(VoiceIdError::io(&part))?;
    out.sync_all().await.map_err(VoiceIdError::io(&part))?;
    drop(out);

    let actual = tokio::fs::metadata(&part)
        .await
        .map_err(VoiceIdError::io(&part))?
        .len();
    if actual != expected {
        if actual > expected {
            let _ = tokio::fs::remove_file(&part).await;
        }
        return Err(VoiceIdError::Bundle(format!(
            "downloaded {actual} bytes, expected {expected}"
        )));
    }
    let part_c = part.clone();
    let digest = tokio::task::spawn_blocking(move || sha256_file(&part_c))
        .await
        .map_err(|e| VoiceIdError::Bundle(format!("checksum task failed: {e}")))??;
    if digest != info.sha256 {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(VoiceIdError::Bundle(
            "the checksum does not match (the file was removed; try again)".into(),
        ));
    }
    tokio::fs::rename(&part, dest)
        .await
        .map_err(VoiceIdError::io(dest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    #[test]
    fn model_info_is_consistent() {
        assert_eq!(MODEL.size_bytes, 29_596_979);
        assert_eq!(MODEL.sha256.len(), 64);
        assert!(MODEL.url.ends_with(MODEL.file));
        assert!(
            model_path_in(Path::new("/m"))
                .ends_with("speaker-campplus-en/3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx")
        );
    }

    async fn serve(body: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let body = body.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_lowercase();
                    let start = req
                        .lines()
                        .find_map(|l| l.strip_prefix("range: bytes="))
                        .and_then(|r| r.trim_end_matches('-').parse::<usize>().ok());
                    let head = match start {
                        Some(s) => format!(
                            "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes {s}-{}/{}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            body.len() - 1,
                            body.len(),
                            body.len() - s
                        ),
                        None => format!(
                            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            body.len()
                        ),
                    };
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&body[start.unwrap_or(0)..]).await;
                });
            }
        });
        format!("http://{addr}/m.onnx")
    }

    fn info_for(url: &str, body: &[u8]) -> ModelInfo {
        let url: &'static str = Box::leak(url.to_owned().into_boxed_str());
        let sha: &'static str = Box::leak(hex(&Sha256::digest(body)).into_boxed_str());
        ModelInfo {
            dir: "m",
            file: "m.onnx",
            url,
            size_bytes: body.len() as u64,
            sha256: sha,
        }
    }

    #[tokio::test]
    async fn download_resumes_verifies_and_renames() {
        let body: Vec<u8> = (0..30_000).map(|i| (i % 251) as u8).collect();
        let url = serve(body.clone()).await;
        let info = info_for(&url, &body);
        let dir = tempfile::tempdir().expect("tempdir");
        let model_dir = dir.path().join("m");
        std::fs::create_dir_all(&model_dir).expect("dir");
        std::fs::write(model_dir.join("m.onnx.part"), &body[..10_000]).expect("seed");
        let mut first = None;
        let path = ensure_model_from(&info, dir.path(), |d, _| {
            first.get_or_insert(d);
        })
        .await
        .expect("download");
        assert_eq!(first, Some(10_000), "resumed");
        assert_eq!(std::fs::read(&path).expect("read"), body);
        assert!(!model_dir.join("m.onnx.part").exists());

        // Already installed: no request needed (the server could be gone).
        let mut calls = 0;
        ensure_model_from(&info, dir.path(), |_, _| calls += 1)
            .await
            .expect("skip");
        assert_eq!(calls, 1);
    }

    #[tokio::test]
    async fn wrong_checksum_or_size_is_rejected_and_nothing_is_installed() {
        let body: Vec<u8> = (0..5_000).map(|i| (i % 13) as u8).collect();
        let url = serve(body.clone()).await;

        let mut bad_sum = info_for(&url, &body);
        bad_sum.sha256 = "0".repeat(64).leak();
        let dir = tempfile::tempdir().expect("tempdir");
        let err = ensure_model_from(&bad_sum, dir.path(), |_, _| {})
            .await
            .expect_err("bad checksum");
        assert!(matches!(err, VoiceIdError::Bundle(_)), "{err}");
        assert!(!dir.path().join("m/m.onnx").exists());
        assert!(!dir.path().join("m/m.onnx.part").exists());

        let mut bad_size = info_for(&url, &body);
        bad_size.size_bytes += 10;
        let err = ensure_model_from(&bad_size, dir.path(), |_, _| {})
            .await
            .expect_err("short");
        assert!(matches!(err, VoiceIdError::Bundle(_)), "{err}");
        assert!(!dir.path().join("m/m.onnx").exists());
    }
}
