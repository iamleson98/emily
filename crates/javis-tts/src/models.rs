//! Kokoro model bundle catalog, downloader and extractor.

use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use futures::StreamExt;
use tokio::io::AsyncWriteExt;

use crate::error::TtsError;

/// Voices of `kokoro-multi-lang-v1_0`, in speaker-id order (from the sherpa-onnx docs).
const VOICES_MULTI_LANG: &[&str] = &[
    "af_alloy",
    "af_aoede",
    "af_bella",
    "af_heart",
    "af_jessica",
    "af_kore",
    "af_nicole",
    "af_nova",
    "af_river",
    "af_sarah",
    "af_sky",
    "am_adam",
    "am_echo",
    "am_eric",
    "am_fenrir",
    "am_liam",
    "am_michael",
    "am_onyx",
    "am_puck",
    "am_santa",
    "bf_alice",
    "bf_emma",
    "bf_isabella",
    "bf_lily",
    "bm_daniel",
    "bm_fable",
    "bm_george",
    "bm_lewis",
    "ef_dora",
    "em_alex",
    "ff_siwis",
    "hf_alpha",
    "hf_beta",
    "hm_omega",
    "hm_psi",
    "if_sara",
    "im_nicola",
    "jf_alpha",
    "jf_gongitsune",
    "jf_nezumi",
    "jf_tebukuro",
    "jm_kumo",
    "pf_dora",
    "pm_alex",
    "pm_santa",
    "zf_xiaobei",
    "zf_xiaoni",
    "zf_xiaoxiao",
    "zf_xiaoyi",
    "zm_yunjian",
    "zm_yunxi",
    "zm_yunxia",
    "zm_yunyang",
];

/// Voices of `kokoro-en-v0_19`, in speaker-id order.
const VOICES_EN_V0_19: &[&str] = &[
    "af",
    "af_bella",
    "af_nicole",
    "af_sarah",
    "af_sky",
    "am_adam",
    "am_michael",
    "bf_emma",
    "bf_isabella",
    "bm_george",
    "bm_lewis",
];

const FILES_MULTI_LANG: &[&str] = &[
    "model.onnx",
    "voices.bin",
    "tokens.txt",
    "espeak-ng-data",
    "dict",
    "lexicon-us-en.txt",
    "lexicon-zh.txt",
];
const FILES_MULTI_LANG_INT8: &[&str] = &[
    "model.int8.onnx",
    "voices.bin",
    "tokens.txt",
    "espeak-ng-data",
    "dict",
    "lexicon-us-en.txt",
    "lexicon-zh.txt",
];
const FILES_EN_V0_19: &[&str] = &["model.onnx", "voices.bin", "tokens.txt", "espeak-ng-data"];

/// Which sherpa-onnx Kokoro layout a bundle uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// `kokoro-multi-lang-v1_0`: needs `dict/` and lexicons.
    MultiLang,
    /// `kokoro-en-v0_19`: model, voices, tokens and espeak data only.
    EnV019,
}

/// A downloadable Kokoro bundle (a `.tar.bz2` that extracts to `models_dir/<id>/`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelInfo {
    /// Catalog id, as used in `tts.kokoro_model` and `javis models download <id>`.
    pub id: &'static str,
    /// Archive file name.
    pub file: &'static str,
    /// Download URL.
    pub url: &'static str,
    /// Exact archive size in bytes.
    pub size_bytes: u64,
    /// One-line description for `javis models list`.
    pub description: &'static str,
    /// Directory layout of the extracted bundle.
    pub layout: Layout,
    /// File name of the ONNX model inside the bundle (`model.onnx`, or `model.int8.onnx`).
    pub model_file: &'static str,
    /// Voice names; the index is the sherpa speaker id.
    pub voices: &'static [&'static str],
    /// Files and directories that must exist in the extracted directory.
    pub required: &'static [&'static str],
}

const CATALOG: &[ModelInfo] = &[
    ModelInfo {
        id: "kokoro-multi-lang",
        file: "kokoro-multi-lang-v1_0.tar.bz2",
        url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/kokoro-multi-lang-v1_0.tar.bz2",
        size_bytes: 349_886_476,
        description: "Kokoro v1.0, English + Chinese, 53 voices including af_heart (recommended).",
        layout: Layout::MultiLang,
        model_file: "model.onnx",
        voices: VOICES_MULTI_LANG,
        required: FILES_MULTI_LANG,
    },
    ModelInfo {
        id: "kokoro-int8-multi-lang",
        file: "kokoro-int8-multi-lang-v1_0.tar.bz2",
        url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/kokoro-int8-multi-lang-v1_0.tar.bz2",
        size_bytes: 132_353_410,
        description: "Kokoro v1.0 int8-quantised, English + Chinese, 53 voices; same voices, smaller download and memory.",
        layout: Layout::MultiLang,
        model_file: "model.int8.onnx",
        voices: VOICES_MULTI_LANG,
        required: FILES_MULTI_LANG_INT8,
    },
    ModelInfo {
        id: "kokoro-en",
        file: "kokoro-en-v0_19.tar.bz2",
        url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/kokoro-en-v0_19.tar.bz2",
        size_bytes: 319_625_534,
        description: "Kokoro v0.19, English only, 11 voices (no af_heart; it maps to af_bella).",
        layout: Layout::EnV019,
        model_file: "model.onnx",
        voices: VOICES_EN_V0_19,
        required: FILES_EN_V0_19,
    },
];

/// All known Kokoro bundles.
pub fn catalog() -> &'static [ModelInfo] {
    CATALOG
}

/// Look up a bundle by catalog id.
pub fn find(id: &str) -> Option<&'static ModelInfo> {
    CATALOG.iter().find(|m| m.id == id)
}

/// The catalog entry matching an extracted directory (a `dict/` folder means multi-lang; a
/// `model.int8.onnx` without a `model.onnx` means the int8 bundle). Used when only a directory
/// is known.
pub fn infer(dir: &Path) -> &'static ModelInfo {
    let layout = if dir.join("dict").is_dir() {
        Layout::MultiLang
    } else {
        Layout::EnV019
    };
    let int8 = dir.join("model.int8.onnx").is_file() && !dir.join("model.onnx").is_file();
    CATALOG
        .iter()
        .find(|m| m.layout == layout && (m.model_file == "model.int8.onnx") == int8)
        .or_else(|| CATALOG.iter().find(|m| m.layout == layout))
        .unwrap_or(&CATALOG[0])
}

/// Resolve config `tts.kokoro_model` (catalog id or absolute directory) to the model directory:
/// `models_dir/<id>` for catalog ids, otherwise the path itself (`~` expanded).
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

/// Entries of `info.required` that are missing (or empty files) in `dir`.
pub fn missing_files(info: &ModelInfo, dir: &Path) -> Vec<&'static str> {
    info.required
        .iter()
        .copied()
        .filter(|name| {
            let p = dir.join(name);
            match std::fs::metadata(&p) {
                Ok(m) if m.is_dir() => false,
                Ok(m) => m.len() == 0,
                Err(_) => true,
            }
        })
        .collect()
}

/// Download the bundle and extract it to `models_dir/<id>/` atomically (extract into a
/// temporary directory, then rename). Skips everything if the directory is already complete.
/// `progress(downloaded, total)` reports archive download progress. A partial `.part` archive is
/// resumed with an HTTP `Range` request when the server supports it. Returns the model directory.
pub async fn download(
    info: &ModelInfo,
    models_dir: &Path,
    mut progress: impl FnMut(u64, u64),
) -> Result<PathBuf, TtsError> {
    let dest = models_dir.join(info.id);
    if missing_files(info, &dest).is_empty() {
        progress(info.size_bytes, info.size_bytes);
        return Ok(dest);
    }
    tokio::fs::create_dir_all(models_dir)
        .await
        .map_err(TtsError::io(models_dir))?;
    let archive = models_dir.join(info.file);
    download_file(info.url, info.size_bytes, &archive, &mut progress).await?;

    let (archive_c, dest_c, info_c) = (archive.clone(), dest.clone(), *info);
    tokio::task::spawn_blocking(move || extract_bundle(&archive_c, &dest_c, &info_c))
        .await
        .map_err(|e| TtsError::Bundle(format!("extraction task failed: {e}")))??;
    // The archive is large and no longer needed.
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
) -> Result<(), TtsError> {
    let parent = dest
        .parent()
        .ok_or_else(|| TtsError::Bundle("destination has no parent".into()))?;
    let tmp = parent.join(format!(".{}.extracting", info.id));
    if tmp.exists() {
        std::fs::remove_dir_all(&tmp).map_err(TtsError::io(&tmp))?;
    }
    std::fs::create_dir_all(&tmp).map_err(TtsError::io(&tmp))?;

    let result = extract_into(archive, &tmp).and_then(|()| {
        let missing = missing_files(info, &tmp);
        if missing.is_empty() {
            Ok(())
        } else {
            Err(TtsError::Bundle(format!(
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
        std::fs::remove_dir_all(dest).map_err(TtsError::io(dest))?;
    }
    std::fs::rename(&tmp, dest).map_err(TtsError::io(dest))
}

fn extract_into(archive: &Path, out: &Path) -> Result<(), TtsError> {
    let file = std::fs::File::open(archive).map_err(TtsError::io(archive))?;
    let decoder = bzip2::read::BzDecoder::new(std::io::BufReader::new(file));
    let mut tar = tar::Archive::new(decoder);
    let bundle_err = |e: std::io::Error| TtsError::Bundle(format!("reading archive: {e}"));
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
                    return Err(TtsError::Bundle(format!(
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
            std::fs::create_dir_all(&target).map_err(TtsError::io(&target))?;
        } else {
            if let Some(p) = target.parent() {
                std::fs::create_dir_all(p).map_err(TtsError::io(p))?;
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
) -> Result<(), TtsError> {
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
        .map_err(|e| TtsError::Http(e.to_string()))?;

    let mut existing = tokio::fs::metadata(&part)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    if existing > expected {
        tokio::fs::remove_file(&part)
            .await
            .map_err(TtsError::io(&part))?;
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
            .map_err(|e| TtsError::Http(e.to_string()))?;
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
                .map_err(TtsError::io(&part))?;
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
                .map_err(TtsError::io(&part))?;
            break (f, resp);
        }
        return Err(TtsError::Http(format!("{url} returned HTTP {status}")));
    };

    let mut downloaded = existing;
    progress(downloaded, expected);
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| TtsError::Http(e.to_string()))?;
        out.write_all(&chunk).await.map_err(TtsError::io(&part))?;
        downloaded += chunk.len() as u64;
        progress(downloaded.min(expected), expected);
    }
    out.flush().await.map_err(TtsError::io(&part))?;
    out.sync_all().await.map_err(TtsError::io(&part))?;
    drop(out);

    let actual = tokio::fs::metadata(&part)
        .await
        .map_err(TtsError::io(&part))?
        .len();
    if actual != expected {
        if actual > expected {
            let _ = tokio::fs::remove_file(&part).await;
        }
        return Err(TtsError::Bundle(format!(
            "downloaded {actual} bytes, expected {expected}"
        )));
    }
    tokio::fs::rename(&part, dest)
        .await
        .map_err(TtsError::io(dest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn catalog_lookups() {
        assert_eq!(catalog().len(), 3);
        let m = find("kokoro-multi-lang").expect("multi-lang");
        assert_eq!(m.size_bytes, 349_886_476);
        assert_eq!(m.voices.len(), 53);
        assert_eq!(m.voices[3], "af_heart");
        let en = find("kokoro-en").expect("en");
        assert_eq!(en.voices.len(), 11);
        assert!(!en.voices.contains(&"af_heart"));
        let q = find("kokoro-int8-multi-lang").expect("int8");
        assert_eq!(q.size_bytes, 132_353_410);
        assert_eq!(q.model_file, "model.int8.onnx");
        assert_eq!(q.voices, m.voices);
        assert!(q.required.contains(&"model.int8.onnx") && !q.required.contains(&"model.onnx"));
        assert!(find("nope").is_none());
        for m in catalog() {
            assert!(m.required.contains(&m.model_file));
            assert!(m.url.ends_with(m.file));
            assert!(m.file.ends_with(".tar.bz2"));
        }
    }

    #[test]
    fn resolve_dir_variants() {
        let base = Path::new("/models");
        assert_eq!(
            resolve_dir("kokoro-en", base),
            Path::new("/models/kokoro-en")
        );
        assert_eq!(resolve_dir("/opt/k", base), Path::new("/opt/k"));
        assert_eq!(resolve_dir("custom", base), Path::new("/models/custom"));
    }

    #[test]
    fn missing_files_reports_absent_and_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let info = find("kokoro-en").expect("en");
        assert_eq!(missing_files(info, dir.path()).len(), 4);
        std::fs::write(dir.path().join("model.onnx"), b"x").expect("w");
        std::fs::write(dir.path().join("voices.bin"), b"").expect("w");
        std::fs::write(dir.path().join("tokens.txt"), b"x").expect("w");
        std::fs::create_dir(dir.path().join("espeak-ng-data")).expect("d");
        assert_eq!(missing_files(info, dir.path()), vec!["voices.bin"]);
    }

    #[test]
    fn infer_layout_from_dict_dir() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(infer(dir.path()).id, "kokoro-en");
        std::fs::create_dir(dir.path().join("dict")).expect("d");
        assert_eq!(infer(dir.path()).id, "kokoro-multi-lang");
        std::fs::write(dir.path().join("model.int8.onnx"), b"x").expect("w");
        assert_eq!(infer(dir.path()).id, "kokoro-int8-multi-lang");
        std::fs::write(dir.path().join("model.onnx"), b"x").expect("w");
        assert_eq!(infer(dir.path()).id, "kokoro-multi-lang");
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

    fn en_entries() -> Vec<(&'static str, Option<&'static [u8]>)> {
        vec![
            ("kokoro-en-v0_19/", None),
            ("kokoro-en-v0_19/model.onnx", Some(b"onnx")),
            ("kokoro-en-v0_19/voices.bin", Some(b"voices")),
            ("kokoro-en-v0_19/tokens.txt", Some(b"tok")),
            ("kokoro-en-v0_19/espeak-ng-data/", None),
            ("kokoro-en-v0_19/espeak-ng-data/en_dict", Some(b"dict")),
        ]
    }

    #[test]
    fn extracts_stripping_top_level_dir_atomically() {
        let dir = tempfile::tempdir().expect("tempdir");
        let archive = dir.path().join("a.tar.bz2");
        make_archive(&archive, &en_entries());
        let dest = dir.path().join("kokoro-en");
        // A stale incomplete install is replaced.
        std::fs::create_dir(&dest).expect("stale");
        std::fs::write(dest.join("junk"), b"x").expect("junk");
        let info = find("kokoro-en").expect("en");
        extract_bundle(&archive, &dest, info).expect("extract");
        assert_eq!(std::fs::read(dest.join("model.onnx")).expect("r"), b"onnx");
        assert_eq!(
            std::fs::read(dest.join("espeak-ng-data/en_dict")).expect("r"),
            b"dict"
        );
        assert!(!dest.join("junk").exists());
        assert!(!dir.path().join(".kokoro-en.extracting").exists());
        assert!(missing_files(info, &dest).is_empty());
    }

    #[test]
    fn incomplete_archive_is_rejected_and_leaves_no_dest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let archive = dir.path().join("a.tar.bz2");
        make_archive(&archive, &[("top/", None), ("top/model.onnx", Some(b"x"))]);
        let dest = dir.path().join("kokoro-en");
        let err = extract_bundle(&archive, &dest, find("kokoro-en").expect("en"))
            .expect_err("incomplete");
        assert!(matches!(err, TtsError::Bundle(_)));
        assert!(!dest.exists());
        assert!(!dir.path().join(".kokoro-en.extracting").exists());
    }

    #[test]
    fn corrupt_archive_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let archive = dir.path().join("a.tar.bz2");
        std::fs::write(&archive, b"definitely not bzip2").expect("w");
        let err = extract_bundle(
            &archive,
            &dir.path().join("d"),
            find("kokoro-en").expect("en"),
        )
        .expect_err("corrupt");
        assert!(matches!(err, TtsError::Bundle(_)));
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
        let dest = dir.path().join("kokoro-en");
        let err =
            extract_bundle(&archive, &dest, find("kokoro-en").expect("en")).expect_err("unsafe");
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
        assert!(matches!(err, TtsError::Bundle(_)));
        assert!(!dest2.exists());
    }

    #[tokio::test]
    async fn download_skips_when_already_installed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let info = find("kokoro-en").expect("en");
        let model = dir.path().join(info.id);
        std::fs::create_dir_all(model.join("espeak-ng-data")).expect("d");
        for f in ["model.onnx", "voices.bin", "tokens.txt"] {
            std::fs::write(model.join(f), b"x").expect("w");
        }
        let mut calls = 0;
        let out = download(info, dir.path(), |_, _| calls += 1)
            .await
            .expect("skip");
        assert_eq!(out, model);
        assert_eq!(calls, 1);
    }
}
