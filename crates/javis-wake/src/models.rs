//! Wake-word model catalog, downloader and extractor.
//!
//! Mirrors `javis-tts`'s model handling: a catalog of `.tar.bz2` bundles that extract (top-level
//! directory stripped) to `models_dir/<id>/`, resumable downloads with size verification, and
//! atomic extraction (temporary directory, verification, rename).

use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use futures::StreamExt;
use tokio::io::AsyncWriteExt;

use crate::error::WakeError;

/// Catalog id of the English zipformer keyword-spotting model.
pub const KWS_EN: &str = "kws-en";

/// Logical entries every KWS bundle must contain; see [`missing_files`].
const REQUIRED: &[&str] = &[
    "tokens.txt",
    "encoder*.onnx",
    "decoder*.onnx",
    "joiner*.onnx",
];

/// A downloadable wake-word bundle (a `.tar.bz2` that extracts to `models_dir/<id>/`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelInfo {
    /// Catalog id, as used by `javis models download <id>`.
    pub id: &'static str,
    /// Archive file name.
    pub file: &'static str,
    /// Download URL.
    pub url: &'static str,
    /// Exact archive size in bytes.
    pub size_bytes: u64,
    /// One-line description for `javis models list`.
    pub description: &'static str,
    /// Logical entries that must exist in the extracted directory (`encoder*.onnx` means "any
    /// file starting with `encoder` and ending in `.onnx`").
    pub required: &'static [&'static str],
}

const CATALOG: &[ModelInfo] = &[ModelInfo {
    id: KWS_EN,
    file: "sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01.tar.bz2",
    url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/kws-models/sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01.tar.bz2",
    size_bytes: 17_626_723,
    description: "Streaming zipformer keyword spotter for the \"Hey Javis\" wake word (English, int8, ~17 MB).",
    required: REQUIRED,
}];

/// All known wake-word bundles.
pub fn catalog() -> &'static [ModelInfo] {
    CATALOG
}

/// Look up a bundle by catalog id.
pub fn find(id: &str) -> Option<&'static ModelInfo> {
    CATALOG.iter().find(|m| m.id == id)
}

/// Resolve a catalog id or directory to the model directory: `models_dir/<id>` for catalog ids,
/// otherwise the path itself (`~` expanded; relative paths are taken relative to `models_dir`).
pub fn resolve_dir(model: &str, models_dir: &Path) -> PathBuf {
    if find(model).is_some() {
        return models_dir.join(model);
    }
    let expanded = javis_core::paths::expand_tilde(model);
    if expanded.is_absolute() {
        expanded
    } else {
        models_dir.join(model)
    }
}

/// The files of an extracted keyword-spotting bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelFiles {
    /// Streaming encoder (int8 when the bundle offers it).
    pub encoder: PathBuf,
    /// Transducer decoder.
    pub decoder: PathBuf,
    /// Transducer joiner.
    pub joiner: PathBuf,
    /// Vocabulary (`<token> <id>` per line).
    pub tokens: PathBuf,
}

/// Pick `<prefix>*.onnx` from `names`, preferring the int8 export.
fn pick(names: &[String], prefix: &str) -> Option<String> {
    let mut candidates: Vec<&String> = names
        .iter()
        .filter(|n| n.starts_with(prefix) && n.ends_with(".onnx"))
        .collect();
    candidates.sort();
    candidates
        .iter()
        .find(|n| n.ends_with(".int8.onnx"))
        .or_else(|| candidates.first())
        .map(|n| (*n).clone())
}

/// Locate the model files inside `dir`. Fails with [`WakeError::ModelMissing`] when incomplete.
pub fn locate(dir: &Path) -> Result<ModelFiles, WakeError> {
    let names = list_files(dir);
    let (encoder, decoder, joiner) = (
        pick(&names, "encoder"),
        pick(&names, "decoder"),
        pick(&names, "joiner"),
    );
    let has_tokens = names.iter().any(|n| n == "tokens.txt");
    match (encoder, decoder, joiner, has_tokens) {
        (Some(e), Some(d), Some(j), true) => Ok(ModelFiles {
            encoder: dir.join(e),
            decoder: dir.join(d),
            joiner: dir.join(j),
            tokens: dir.join("tokens.txt"),
        }),
        _ => Err(WakeError::ModelMissing {
            dir: dir.to_path_buf(),
            missing: missing_in(&names, REQUIRED).join(", "),
            id: KWS_EN.to_owned(),
        }),
    }
}

/// Names of the non-empty regular files directly inside `dir` (empty if it cannot be read).
fn list_files(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(Result::ok)
                .filter(|e| e.metadata().is_ok_and(|m| m.is_file() && m.len() > 0))
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default()
}

fn missing_in(names: &[String], required: &[&'static str]) -> Vec<&'static str> {
    required
        .iter()
        .copied()
        .filter(|req| match req.strip_suffix("*.onnx") {
            Some(prefix) => pick(names, prefix).is_none(),
            None => !names.iter().any(|n| n == req),
        })
        .collect()
}

/// Entries of `info.required` that are missing (or empty files) in `dir`.
pub fn missing_files(info: &ModelInfo, dir: &Path) -> Vec<&'static str> {
    missing_in(&list_files(dir), info.required)
}

/// Download the bundle and extract it to `models_dir/<id>/` atomically. Skips everything if the
/// directory is already complete. `progress(downloaded, total)` reports archive download
/// progress; a partial `.part` archive is resumed with an HTTP `Range` request when the server
/// supports it. Returns the model directory.
pub async fn download(
    info: &ModelInfo,
    models_dir: &Path,
    mut progress: impl FnMut(u64, u64),
) -> Result<PathBuf, WakeError> {
    let dest = models_dir.join(info.id);
    if missing_files(info, &dest).is_empty() {
        progress(info.size_bytes, info.size_bytes);
        return Ok(dest);
    }
    tokio::fs::create_dir_all(models_dir)
        .await
        .map_err(WakeError::io(models_dir))?;
    let archive = models_dir.join(info.file);
    download_file(info.url, info.size_bytes, &archive, &mut progress).await?;

    let (archive_c, dest_c, info_c) = (archive.clone(), dest.clone(), *info);
    tokio::task::spawn_blocking(move || extract_bundle(&archive_c, &dest_c, &info_c))
        .await
        .map_err(|e| WakeError::Bundle(format!("extraction task failed: {e}")))??;
    if let Err(e) = tokio::fs::remove_file(&archive).await {
        tracing::warn!(error = %e, "could not remove downloaded archive");
    }
    Ok(dest)
}

/// Extract a `.tar.bz2` bundle into `dest`, stripping the single top-level directory. Extracts to
/// a sibling temporary directory first, verifies `info.required`, then renames into place.
pub(crate) fn extract_bundle(
    archive: &Path,
    dest: &Path,
    info: &ModelInfo,
) -> Result<(), WakeError> {
    let parent = dest
        .parent()
        .ok_or_else(|| WakeError::Bundle("destination has no parent".into()))?;
    let tmp = parent.join(format!(".{}.extracting", info.id));
    if tmp.exists() {
        std::fs::remove_dir_all(&tmp).map_err(WakeError::io(&tmp))?;
    }
    std::fs::create_dir_all(&tmp).map_err(WakeError::io(&tmp))?;

    let result = extract_into(archive, &tmp).and_then(|()| {
        let missing = missing_files(info, &tmp);
        if missing.is_empty() {
            Ok(())
        } else {
            Err(WakeError::Bundle(format!(
                "archive is missing {}",
                missing.join(", ")
            )))
        }
    });
    if let Err(e) = result {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(e);
    }
    if dest.exists() {
        std::fs::remove_dir_all(dest).map_err(WakeError::io(dest))?;
    }
    std::fs::rename(&tmp, dest).map_err(WakeError::io(dest))
}

fn extract_into(archive: &Path, out: &Path) -> Result<(), WakeError> {
    let file = std::fs::File::open(archive).map_err(WakeError::io(archive))?;
    let decoder = bzip2::read::BzDecoder::new(std::io::BufReader::new(file));
    let mut tar = tar::Archive::new(decoder);
    let bundle_err = |e: std::io::Error| WakeError::Bundle(format!("reading archive: {e}"));
    for entry in tar.entries().map_err(bundle_err)? {
        let mut entry = entry.map_err(bundle_err)?;
        let kind = entry.header().entry_type();
        if !(kind.is_file() || kind.is_dir()) {
            continue; // skip symlinks, hard links, pax headers
        }
        let path = entry.path().map_err(bundle_err)?.into_owned();
        // Strip the top-level directory; refuse anything that could escape `out`.
        let mut rel = PathBuf::new();
        for (i, comp) in path.components().enumerate() {
            match comp {
                Component::Normal(c) if i > 0 => rel.push(c),
                Component::Normal(_) | Component::CurDir => {}
                _ => {
                    return Err(WakeError::Bundle(format!(
                        "unsafe path in archive: {}",
                        path.display()
                    )));
                }
            }
        }
        if rel.as_os_str().is_empty() {
            continue;
        }
        let target = out.join(&rel);
        if kind.is_dir() {
            std::fs::create_dir_all(&target).map_err(WakeError::io(&target))?;
        } else {
            if let Some(p) = target.parent() {
                std::fs::create_dir_all(p).map_err(WakeError::io(p))?;
            }
            entry.unpack(&target).map_err(bundle_err)?;
        }
    }
    Ok(())
}

/// Does `Content-Range: bytes <start>-...` begin at `start`?
fn range_starts_at(header: Option<&str>, start: u64) -> bool {
    header
        .and_then(|h| h.strip_prefix("bytes "))
        .and_then(|h| h.split('-').next())
        .and_then(|s| s.trim().parse::<u64>().ok())
        == Some(start)
}

/// Stream `url` to `dest` via `dest.part`, resuming and verifying the size.
pub(crate) async fn download_file(
    url: &str,
    expected: u64,
    dest: &Path,
    progress: &mut impl FnMut(u64, u64),
) -> Result<(), WakeError> {
    if tokio::fs::metadata(dest)
        .await
        .is_ok_and(|m| m.len() == expected)
    {
        progress(expected, expected);
        return Ok(());
    }
    let mut part_name = dest.as_os_str().to_owned();
    part_name.push(".part");
    let part = PathBuf::from(part_name);

    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(60))
        .user_agent(concat!("javis/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| WakeError::Http(e.to_string()))?;

    let mut existing = tokio::fs::metadata(&part)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    if existing > expected {
        tokio::fs::remove_file(&part)
            .await
            .map_err(WakeError::io(&part))?;
        existing = 0;
    }

    let mut retried = false;
    let (mut out, resp) = loop {
        let mut req = client.get(url);
        if existing > 0 {
            req = req.header(reqwest::header::RANGE, format!("bytes={existing}-"));
        }
        let resp = req
            .send()
            .await
            .map_err(|e| WakeError::Http(e.to_string()))?;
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
                .map_err(WakeError::io(&part))?;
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
                .map_err(WakeError::io(&part))?;
            break (f, resp);
        }
        return Err(WakeError::Http(format!("{url} returned HTTP {status}")));
    };

    let mut downloaded = existing;
    progress(downloaded, expected);
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| WakeError::Http(e.to_string()))?;
        out.write_all(&chunk).await.map_err(WakeError::io(&part))?;
        downloaded += chunk.len() as u64;
        progress(downloaded.min(expected), expected);
    }
    out.flush().await.map_err(WakeError::io(&part))?;
    out.sync_all().await.map_err(WakeError::io(&part))?;
    drop(out);

    let actual = tokio::fs::metadata(&part)
        .await
        .map_err(WakeError::io(&part))?
        .len();
    if actual != expected {
        if actual > expected {
            let _ = tokio::fs::remove_file(&part).await;
        }
        return Err(WakeError::Bundle(format!(
            "downloaded {actual} bytes, expected {expected}"
        )));
    }
    tokio::fs::rename(&part, dest)
        .await
        .map_err(WakeError::io(dest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    #[test]
    fn catalog_has_the_english_model() {
        assert_eq!(catalog().len(), 1);
        let m = find(KWS_EN).expect("kws-en");
        assert_eq!(m.size_bytes, 17_626_723);
        assert!(m.url.ends_with(m.file) && m.file.ends_with(".tar.bz2"));
        assert!(find("nope").is_none());
    }

    #[test]
    fn resolve_dir_variants() {
        let base = Path::new("/models");
        assert_eq!(resolve_dir("kws-en", base), Path::new("/models/kws-en"));
        assert_eq!(resolve_dir("/opt/k", base), Path::new("/opt/k"));
        assert_eq!(resolve_dir("custom", base), Path::new("/models/custom"));
    }

    fn touch(dir: &Path, names: &[&str]) {
        for n in names {
            std::fs::write(dir.join(n), b"x").expect("write");
        }
    }

    #[test]
    fn locate_prefers_int8_and_reports_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let info = find(KWS_EN).expect("kws");
        assert_eq!(missing_files(info, dir.path()).len(), 4);
        touch(
            dir.path(),
            &[
                "tokens.txt",
                "encoder-a.onnx",
                "encoder-a.int8.onnx",
                "decoder-a.onnx",
            ],
        );
        assert_eq!(
            missing_files(info, dir.path()),
            vec!["joiner*.onnx"],
            "joiner absent"
        );
        assert!(matches!(
            locate(dir.path()),
            Err(WakeError::ModelMissing { .. })
        ));
        touch(dir.path(), &["joiner-a.onnx", "joiner-a.int8.onnx"]);
        let f = locate(dir.path()).expect("complete");
        assert!(f.encoder.ends_with("encoder-a.int8.onnx"));
        assert!(f.decoder.ends_with("decoder-a.onnx"));
        assert!(f.joiner.ends_with("joiner-a.int8.onnx"));
        assert!(f.tokens.ends_with("tokens.txt"));
    }

    /// Build a tar.bz2 from `(path, contents)`; `None` contents = directory.
    fn make_archive(path: &Path, entries: &[(&str, Option<&[u8]>)]) {
        let file = std::fs::File::create(path).expect("create");
        let enc = bzip2::write::BzEncoder::new(file, bzip2::Compression::fast());
        let mut b = tar::Builder::new(enc);
        for (name, data) in entries {
            let mut h = tar::Header::new_gnu();
            match data {
                Some(d) => {
                    h.set_entry_type(tar::EntryType::Regular);
                    h.set_size(d.len() as u64);
                    h.set_mode(0o644);
                    h.set_cksum();
                    b.append_data(&mut h, name, *d).expect("append");
                }
                None => {
                    h.set_entry_type(tar::EntryType::Directory);
                    h.set_size(0);
                    h.set_mode(0o755);
                    h.set_cksum();
                    b.append_data(&mut h, name, std::io::empty())
                        .expect("append dir");
                }
            }
        }
        b.into_inner()
            .expect("finish tar")
            .finish()
            .expect("finish bz2");
    }

    #[test]
    fn extracts_stripping_top_level_dir_atomically() {
        let dir = tempfile::tempdir().expect("tempdir");
        let archive = dir.path().join("a.tar.bz2");
        make_archive(
            &archive,
            &[
                ("top/", None),
                ("top/tokens.txt", Some(b"a 0")),
                ("top/encoder-x.int8.onnx", Some(b"e")),
                ("top/decoder-x.onnx", Some(b"d")),
                ("top/joiner-x.onnx", Some(b"j")),
                ("top/test_wavs/", None),
                ("top/test_wavs/0.wav", Some(b"w")),
            ],
        );
        let dest = dir.path().join("kws-en");
        std::fs::create_dir(&dest).expect("stale");
        std::fs::write(dest.join("junk"), b"x").expect("junk");
        let info = find(KWS_EN).expect("kws");
        extract_bundle(&archive, &dest, info).expect("extract");
        assert!(dest.join("test_wavs/0.wav").is_file());
        assert!(!dest.join("junk").exists());
        assert!(!dir.path().join(".kws-en.extracting").exists());
        assert!(locate(&dest).is_ok());
    }

    #[test]
    fn incomplete_or_corrupt_archive_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let info = find(KWS_EN).expect("kws");
        let archive = dir.path().join("a.tar.bz2");
        make_archive(&archive, &[("top/", None), ("top/tokens.txt", Some(b"x"))]);
        let dest = dir.path().join("kws-en");
        let err = extract_bundle(&archive, &dest, info).expect_err("incomplete");
        assert!(matches!(err, WakeError::Bundle(_)));
        assert!(!dest.exists());
        assert!(!dir.path().join(".kws-en.extracting").exists());

        std::fs::write(&archive, b"definitely not bzip2").expect("w");
        let err = extract_bundle(&archive, &dest, info).expect_err("corrupt");
        assert!(matches!(err, WakeError::Bundle(_)));
    }

    #[test]
    fn path_traversal_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let archive = dir.path().join("a.tar.bz2");
        // Write the raw header bytes: the tar builder itself refuses "..".
        let file = std::fs::File::create(&archive).expect("create");
        let enc = bzip2::write::BzEncoder::new(file, bzip2::Compression::fast());
        let mut b = tar::Builder::new(enc);
        let mut h = tar::Header::new_gnu();
        h.as_old_mut().name[..11].copy_from_slice(b"top/../evil");
        h.set_size(1);
        h.set_entry_type(tar::EntryType::Regular);
        h.set_mode(0o644);
        h.set_cksum();
        b.append(&h, &b"x"[..]).expect("append");
        b.into_inner().expect("tar").finish().expect("bz2");
        let dest = dir.path().join("kws-en");
        let err = extract_bundle(&archive, &dest, find(KWS_EN).expect("kws")).expect_err("unsafe");
        assert!(err.to_string().contains("unsafe path"), "{err}");
        assert!(!dir.path().join("evil").exists());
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
        format!("http://{addr}/a.tar.bz2")
    }

    #[tokio::test]
    async fn download_resumes_and_verifies_size() {
        let body: Vec<u8> = (0..30_000).map(|i| (i % 251) as u8).collect();
        let url = serve(body.clone()).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("a.tar.bz2");
        std::fs::write(dir.path().join("a.tar.bz2.part"), &body[..10_000]).expect("seed");
        let mut first = None;
        download_file(&url, 30_000, &dest, &mut |d, _| {
            first.get_or_insert(d);
        })
        .await
        .expect("resume");
        assert_eq!(first, Some(10_000));
        assert_eq!(std::fs::read(&dest).expect("r"), body);

        let dest2 = dir.path().join("b.tar.bz2");
        let err = download_file(&url, 40_000, &dest2, &mut |_, _| {})
            .await
            .expect_err("short");
        assert!(matches!(err, WakeError::Bundle(_)));
        assert!(!dest2.exists());
    }

    #[tokio::test]
    async fn download_skips_when_already_installed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let info = find(KWS_EN).expect("kws");
        let model = dir.path().join(info.id);
        std::fs::create_dir_all(&model).expect("d");
        touch(
            &model,
            &[
                "tokens.txt",
                "encoder-a.onnx",
                "decoder-a.onnx",
                "joiner-a.onnx",
            ],
        );
        let mut calls = 0;
        let out = download(info, dir.path(), |_, _| calls += 1)
            .await
            .expect("skip");
        assert_eq!(out, model);
        assert_eq!(calls, 1);
    }
}
