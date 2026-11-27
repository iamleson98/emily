//! Whisper model catalog and downloader.

use std::path::{Path, PathBuf};
use std::time::Duration;

use futures::StreamExt;
use tokio::io::AsyncWriteExt;

use crate::error::SttError;

/// A downloadable whisper.cpp ggml model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelInfo {
    /// Catalog id, as used in `stt.model` and `javis models download <id>`.
    pub id: &'static str,
    /// File name under the models directory.
    pub file: &'static str,
    /// Download URL.
    pub url: &'static str,
    /// Exact size of the file in bytes (used for verification and resume).
    pub size_bytes: u64,
    /// One-line description for `javis models list`.
    pub description: &'static str,
}

const CATALOG: &[ModelInfo] = &[
    ModelInfo {
        id: "large-v3-turbo-q5_0",
        file: "ggml-large-v3-turbo-q5_0.bin",
        url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo-q5_0.bin",
        size_bytes: 574_041_195,
        description: "Large-v3 turbo, 5-bit quantized. Multilingual, best speed/accuracy balance (default).",
    },
    ModelInfo {
        id: "large-v3-turbo",
        file: "ggml-large-v3-turbo.bin",
        url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo.bin",
        size_bytes: 1_624_555_275,
        description: "Large-v3 turbo, full precision. Multilingual, highest accuracy, 1.6 GB.",
    },
    ModelInfo {
        id: "small.en",
        file: "ggml-small.en.bin",
        url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small.en.bin",
        size_bytes: 487_614_201,
        description: "Small, English only. Good accuracy, fast.",
    },
    ModelInfo {
        id: "base.en",
        file: "ggml-base.en.bin",
        url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.en.bin",
        size_bytes: 147_964_211,
        description: "Base, English only. Tiny and fastest; lower accuracy.",
    },
];

/// All known models.
pub fn catalog() -> &'static [ModelInfo] {
    CATALOG
}

/// Look up a model by catalog id.
pub fn find(id: &str) -> Option<&'static ModelInfo> {
    CATALOG.iter().find(|m| m.id == id)
}

/// Resolve config `stt.model` (catalog id or absolute path) to a file path under `models_dir`.
///
/// A catalog id maps to `models_dir/<file>`. An absolute path (or one starting with `~`) is
/// used as given. Anything else is treated as a file name inside `models_dir`.
pub fn resolve_path(model: &str, models_dir: &Path) -> PathBuf {
    if let Some(info) = find(model) {
        return models_dir.join(info.file);
    }
    let expanded = javis_core::paths::expand_tilde(model);
    if expanded.is_absolute() {
        expanded
    } else {
        models_dir.join(model)
    }
}

fn io_err(path: &Path) -> impl FnOnce(std::io::Error) -> SttError + '_ {
    move |source| SttError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// Download to `models_dir` atomically (".part" then rename), verifying size; calls
/// `progress(downloaded, total)`. Skips if the file already exists with the right size.
/// A leftover `.part` file is resumed with an HTTP `Range` request when the server supports it.
pub async fn download(
    info: &ModelInfo,
    models_dir: &Path,
    progress: impl FnMut(u64, u64),
) -> Result<PathBuf, SttError> {
    let dest = models_dir.join(info.file);
    download_file(info.url, info.size_bytes, &dest, progress).await?;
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

pub(crate) async fn download_file(
    url: &str,
    expected: u64,
    dest: &Path,
    mut progress: impl FnMut(u64, u64),
) -> Result<(), SttError> {
    if tokio::fs::metadata(dest)
        .await
        .is_ok_and(|m| m.len() == expected)
    {
        progress(expected, expected);
        return Ok(());
    }
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(io_err(parent))?;
    }
    let mut part_name = dest.as_os_str().to_owned();
    part_name.push(".part");
    let part = PathBuf::from(part_name);

    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(60))
        .user_agent(concat!("javis/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| SttError::Http(e.to_string()))?;

    let mut existing = tokio::fs::metadata(&part)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    if existing > expected {
        tokio::fs::remove_file(&part).await.map_err(io_err(&part))?;
        existing = 0;
    }

    let mut retried_from_zero = false;
    let (mut out, resp) = loop {
        let mut req = client.get(url);
        if existing > 0 {
            req = req.header(reqwest::header::RANGE, format!("bytes={existing}-"));
        }
        let resp = req
            .send()
            .await
            .map_err(|e| SttError::Http(e.to_string()))?;
        let status = resp.status();
        let content_range = resp
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok());

        if status == reqwest::StatusCode::PARTIAL_CONTENT
            && range_starts_at(content_range, existing)
        {
            tracing::info!(existing, "resuming download");
            let file = tokio::fs::OpenOptions::new()
                .append(true)
                .open(&part)
                .await
                .map_err(io_err(&part))?;
            break (file, resp);
        }
        if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && !retried_from_zero {
            // Stale partial file; start over.
            existing = 0;
            retried_from_zero = true;
            let _ = tokio::fs::remove_file(&part).await;
            continue;
        }
        if status == reqwest::StatusCode::OK {
            // Server ignored the range (or this is a fresh download): write from scratch.
            existing = 0;
            let file = tokio::fs::File::create(&part)
                .await
                .map_err(io_err(&part))?;
            break (file, resp);
        }
        return Err(SttError::Http(format!("{url} returned HTTP {status}")));
    };

    let mut downloaded = existing;
    progress(downloaded, expected);
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| SttError::Http(e.to_string()))?;
        out.write_all(&chunk).await.map_err(io_err(&part))?;
        downloaded += chunk.len() as u64;
        progress(downloaded.min(expected), expected);
    }
    out.flush().await.map_err(io_err(&part))?;
    out.sync_all().await.map_err(io_err(&part))?;
    drop(out);

    let actual = tokio::fs::metadata(&part)
        .await
        .map_err(io_err(&part))?
        .len();
    if actual != expected {
        if actual > expected {
            let _ = tokio::fs::remove_file(&part).await;
        }
        return Err(SttError::SizeMismatch { expected, actual });
    }
    tokio::fs::rename(&part, dest).await.map_err(io_err(dest))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn catalog_has_four_models_with_unique_ids() {
        let ids: Vec<_> = catalog().iter().map(|m| m.id).collect();
        assert_eq!(ids.len(), 4);
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), 4);
        for m in catalog() {
            assert!(m.url.starts_with("https://"));
            assert!(m.file.ends_with(".bin"));
            assert!(m.size_bytes > 100_000_000);
        }
    }

    #[test]
    fn find_by_id() {
        let m = find("large-v3-turbo-q5_0").expect("default model in catalog");
        assert_eq!(m.size_bytes, 574_041_195);
        assert!(find("nope").is_none());
    }

    #[test]
    fn resolve_catalog_id_and_paths() {
        let dir = Path::new("/models");
        assert_eq!(
            resolve_path("base.en", dir),
            Path::new("/models/ggml-base.en.bin")
        );
        assert_eq!(
            resolve_path("/abs/custom.bin", dir),
            Path::new("/abs/custom.bin")
        );
        assert_eq!(
            resolve_path("custom.bin", dir),
            Path::new("/models/custom.bin")
        );
    }

    #[test]
    fn content_range_parsing() {
        assert!(range_starts_at(Some("bytes 100-199/200"), 100));
        assert!(!range_starts_at(Some("bytes 0-199/200"), 100));
        assert!(!range_starts_at(Some("garbage"), 100));
        assert!(!range_starts_at(None, 100));
    }

    /// Minimal HTTP server over `body`. `ranges` controls whether `Range` is honoured.
    async fn serve(body: Vec<u8>, ranges: bool) -> String {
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
                        .and_then(|r| r.trim_end_matches('-').parse::<usize>().ok())
                        .filter(|_| ranges);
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
        format!("http://{addr}/model.bin")
    }

    fn payload(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i % 251) as u8).collect()
    }

    #[tokio::test]
    async fn downloads_verifies_and_reports_progress() {
        let body = payload(50_000);
        let url = serve(body.clone(), true).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("m.bin");
        let mut last = (0, 0);
        download_file(&url, body.len() as u64, &dest, |d, t| last = (d, t))
            .await
            .expect("download");
        assert_eq!(last, (50_000, 50_000));
        assert_eq!(std::fs::read(&dest).expect("read"), body);
        assert!(!dir.path().join("m.bin.part").exists());
        // Second call is a no-op even with an unreachable server.
        download_file("http://127.0.0.1:1/x", body.len() as u64, &dest, |_, _| {})
            .await
            .expect("skip existing");
    }

    #[tokio::test]
    async fn resumes_partial_file_with_range() {
        let body = payload(40_000);
        let url = serve(body.clone(), true).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("m.bin");
        std::fs::write(dir.path().join("m.bin.part"), &body[..15_000]).expect("seed part");
        let mut first = None;
        download_file(&url, 40_000, &dest, |d, _| {
            first.get_or_insert(d);
        })
        .await
        .expect("resume");
        assert_eq!(first, Some(15_000), "progress starts at the resumed offset");
        assert_eq!(std::fs::read(&dest).expect("read"), body);
    }

    #[tokio::test]
    async fn restarts_when_server_ignores_range() {
        let body = payload(30_000);
        let url = serve(body.clone(), false).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("m.bin");
        std::fs::write(dir.path().join("m.bin.part"), b"stale junk").expect("seed part");
        download_file(&url, 30_000, &dest, |_, _| {})
            .await
            .expect("restart");
        assert_eq!(std::fs::read(&dest).expect("read"), body);
    }

    #[tokio::test]
    async fn size_mismatch_is_an_error_and_keeps_no_final_file() {
        let url = serve(payload(1_000), true).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("m.bin");
        let err = download_file(&url, 2_000, &dest, |_, _| {})
            .await
            .expect_err("short");
        assert!(matches!(
            err,
            SttError::SizeMismatch {
                expected: 2_000,
                actual: 1_000
            }
        ));
        assert!(!dest.exists());
    }
}
