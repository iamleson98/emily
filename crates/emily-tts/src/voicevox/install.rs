//! Where VOICEVOX lives on disk, and how `emily models download voicevox` puts it there.
//!
//! Layout under `models_dir/voicevox/`:
//!
//! ```text
//! lib/     libvoicevox_core, VOICEVOX's onnxruntime, LICENSE and TERMS texts
//! dict/    open_jtalk_dic_utf_8-1.11/   (Open JTalk dictionary)
//! voices/  6.vvm (No.7), TERMS.txt     (more *.vvm files are picked up too)
//! ```
//!
//! Everything is version-pinned. Five files are downloaded (about 89 MB on Apple Silicon) into
//! a temporary directory, unpacked into a staging directory, checked, and only then renamed to
//! `voicevox/`, so an interrupted download never leaves a half-installed engine behind.

use std::io::Read;
use std::path::{Component, Path, PathBuf};

use crate::error::TtsError;
use crate::models::download_file;

/// Catalog id, as in `emily models download voicevox`.
pub const ID: &str = "voicevox";

/// One-line description for `emily models list`.
pub const DESCRIPTION: &str = "VOICEVOX 0.17 Japanese voice (No.7, free for personal use with the credit \"VOICEVOX:No.7\"); \
used for Japanese speech instead of the robotic macOS voice.";

/// Name of the Open JTalk dictionary directory inside `dict/`.
const DICT_NAME: &str = "open_jtalk_dic_utf_8-1.11";
const DICT_URL: &str =
    "https://github.com/r9y9/open_jtalk/releases/download/v1.11.1/open_jtalk_dic_utf_8-1.11.tar.gz";
const DICT_SIZE: u64 = 23_646_843;
/// No.7 (speaker "No.7", styles ノーマル, アナウンス, 読み聞かせ).
const VVM_URL: &str = "https://github.com/VOICEVOX/voicevox_vvm/releases/download/0.17.1/6.vvm";
const VVM_SIZE: u64 = 59_304_854;
const TERMS_URL: &str =
    "https://github.com/VOICEVOX/voicevox_vvm/releases/download/0.17.1/TERMS.txt";
const TERMS_SIZE: u64 = 15_990;

#[cfg(target_os = "macos")]
const CORE_LIB: &str = "libvoicevox_core.dylib";
#[cfg(target_os = "macos")]
const ORT_LIB: &str = "libvoicevox_onnxruntime.1.17.3.dylib";
#[cfg(windows)]
const CORE_LIB: &str = "voicevox_core.dll";
#[cfg(windows)]
const ORT_LIB: &str = "voicevox_onnxruntime.dll";
#[cfg(not(any(target_os = "macos", windows)))]
const CORE_LIB: &str = "libvoicevox_core.so";
#[cfg(not(any(target_os = "macos", windows)))]
const ORT_LIB: &str = "libvoicevox_onnxruntime.so.1.17.3";

/// The platform-specific downloads: the core library (zip) and onnxruntime (tgz).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Build {
    /// `voicevox_core-<platform>-0.17.1.zip`.
    pub core_url: &'static str,
    /// Exact size of the core zip.
    pub core_size: u64,
    /// `voicevox_onnxruntime-<platform>-1.17.3.tgz`.
    pub ort_url: &'static str,
    /// Exact size of the onnxruntime archive.
    pub ort_size: u64,
}

macro_rules! build {
    ($core:literal, $core_size:expr, $ort:literal, $ort_size:expr) => {
        Some(Build {
            core_url: concat!(
                "https://github.com/VOICEVOX/voicevox_core/releases/download/0.17.1/voicevox_core-",
                $core,
                "-0.17.1.zip"
            ),
            core_size: $core_size,
            ort_url: concat!(
                "https://github.com/VOICEVOX/onnxruntime-builder/releases/download/voicevox_onnxruntime-1.17.3/voicevox_onnxruntime-",
                $ort,
                "-1.17.3.tgz"
            ),
            ort_size: $ort_size,
        })
    };
}

/// The VOICEVOX build for this platform, `None` where VOICEVOX publishes none.
pub fn build() -> Option<Build> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        build!("osx-arm64", 1_188_914, "osx-arm64", 5_061_505)
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        build!("osx-x64", 1_261_129, "osx-x86_64", 5_886_886)
    } else if cfg!(all(windows, target_arch = "x86_64")) {
        build!("windows-x64", 1_462_186, "win-x64", 4_650_448)
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        build!("linux-x64", 1_457_717, "linux-x64", 6_765_720)
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        build!("linux-arm64", 1_413_960, "linux-arm64", 6_177_662)
    } else {
        None
    }
}

/// Total download size in bytes (0 where there is no build).
pub fn total_size() -> u64 {
    build().map_or(0, |b| {
        b.core_size + b.ort_size + DICT_SIZE + VVM_SIZE + TERMS_SIZE
    })
}

/// The install directory under `models_dir`.
pub fn dir(models_dir: &Path) -> PathBuf {
    models_dir.join(ID)
}

/// The core library inside an install directory.
pub(super) fn core_lib(dir: &Path) -> PathBuf {
    dir.join("lib").join(CORE_LIB)
}

/// VOICEVOX's onnxruntime inside an install directory.
pub(super) fn ort_lib(dir: &Path) -> PathBuf {
    dir.join("lib").join(ORT_LIB)
}

/// The Open JTalk dictionary inside an install directory.
pub(super) fn dict_dir(dir: &Path) -> PathBuf {
    dir.join("dict").join(DICT_NAME)
}

/// `voices/`, which holds the `.vvm` voice models.
pub(super) fn voices_dir(dir: &Path) -> PathBuf {
    dir.join("voices")
}

/// The `.vvm` files of an install directory, sorted.
pub(super) fn voice_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(voices_dir(dir))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "vvm") && p.is_file())
        .collect();
    files.sort();
    files
}

fn is_nonempty_file(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() > 0)
}

/// Required entries that are missing from an install directory (empty = installed).
pub fn missing_files(dir: &Path) -> Vec<String> {
    if build().is_none() {
        return vec!["a VOICEVOX build for this platform".to_owned()];
    }
    let mut missing = Vec::new();
    let mut need = |rel: PathBuf| {
        if !is_nonempty_file(&dir.join(&rel)) {
            missing.push(rel.display().to_string());
        }
    };
    need(Path::new("lib").join(CORE_LIB));
    need(Path::new("lib").join(ORT_LIB));
    for f in ["sys.dic", "unk.dic", "char.bin", "matrix.bin"] {
        need(Path::new("dict").join(DICT_NAME).join(f));
    }
    if voice_files(dir).is_empty() {
        missing.push("voices/*.vvm".to_owned());
    }
    missing
}

/// Text that changes when the installed engine or its voice models change (names, sizes and
/// modification times of the core library and the `.vvm` files); empty when nothing is
/// installed. For [`crate::TextToSpeech::cache_identity`].
pub fn signature(models_dir: &Path) -> String {
    let dir = dir(models_dir);
    let part = |p: &Path| {
        let meta = std::fs::metadata(p).ok();
        let secs = meta
            .as_ref()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        let name = p.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        format!("{name}:{}:{secs}", meta.map_or(0, |m| m.len()))
    };
    std::iter::once(core_lib(&dir))
        .chain(voice_files(&dir))
        .map(|p| part(&p))
        .collect::<Vec<_>>()
        .join(",")
}

/// Is VOICEVOX fully installed under `models_dir`?
pub fn is_installed(models_dir: &Path) -> bool {
    missing_files(&dir(models_dir)).is_empty()
}

/// Download and install VOICEVOX into `models_dir/voicevox/`, atomically. Skips everything if it
/// is already complete. `progress(done, total)` counts bytes over all five downloads. A partial
/// download is resumed on the next call. Returns the install directory.
pub async fn download(
    models_dir: &Path,
    mut progress: impl FnMut(u64, u64),
) -> Result<PathBuf, TtsError> {
    let dest = dir(models_dir);
    let total = total_size();
    let build = build()
        .ok_or_else(|| TtsError::Bundle("VOICEVOX has no build for this platform".into()))?;
    if missing_files(&dest).is_empty() {
        progress(total, total);
        return Ok(dest);
    }
    tokio::fs::create_dir_all(models_dir)
        .await
        .map_err(TtsError::io(models_dir))?;
    // Downloads (resumable) live next to the final directory so a rename never crosses disks.
    let downloads = models_dir.join(".voicevox.download");
    tokio::fs::create_dir_all(&downloads)
        .await
        .map_err(TtsError::io(&downloads))?;
    let parts = [
        (build.core_url, build.core_size, "core.zip"),
        (build.ort_url, build.ort_size, "onnxruntime.tgz"),
        (DICT_URL, DICT_SIZE, "dict.tar.gz"),
        (VVM_URL, VVM_SIZE, "6.vvm"),
        (TERMS_URL, TERMS_SIZE, "TERMS.txt"),
    ];
    let mut done_before = 0;
    for (url, size, name) in parts {
        let base = done_before;
        download_file(url, size, &downloads.join(name), &mut |d, _| {
            progress(base + d, total);
        })
        .await?;
        done_before += size;
    }

    let (downloads_c, dest_c) = (downloads.clone(), dest.clone());
    tokio::task::spawn_blocking(move || install_from(&downloads_c, &dest_c))
        .await
        .map_err(|e| TtsError::Bundle(format!("install task failed: {e}")))??;
    if let Err(e) = tokio::fs::remove_dir_all(&downloads).await {
        tracing::warn!(error = %e, "could not remove VOICEVOX downloads");
    }
    progress(total, total);
    Ok(dest)
}

/// Unpack the downloaded files (`core.zip`, `onnxruntime.tgz`, `dict.tar.gz`, `6.vvm`,
/// `TERMS.txt` in `downloads`) into a staging directory next to `dest`, check it, then rename it
/// to `dest`.
pub(crate) fn install_from(downloads: &Path, dest: &Path) -> Result<(), TtsError> {
    let parent = dest
        .parent()
        .ok_or_else(|| TtsError::Bundle("destination has no parent".into()))?;
    let staging = parent.join(".voicevox.installing");
    if staging.exists() {
        std::fs::remove_dir_all(&staging).map_err(TtsError::io(&staging))?;
    }
    std::fs::create_dir_all(staging.join("voices")).map_err(TtsError::io(&staging))?;

    let result = unpack_all(downloads, &staging).and_then(|()| {
        let missing = missing_files(&staging);
        if missing.is_empty() {
            Ok(())
        } else {
            Err(TtsError::Bundle(format!(
                "VOICEVOX archives are missing {}",
                missing.join(", ")
            )))
        }
    });
    if let Err(e) = result {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e);
    }
    if dest.exists() {
        std::fs::remove_dir_all(dest).map_err(TtsError::io(dest))?;
    }
    std::fs::rename(&staging, dest).map_err(TtsError::io(dest))
}

fn unpack_all(downloads: &Path, out: &Path) -> Result<(), TtsError> {
    // Core: lib/<library>; the licence text goes next to the library.
    extract_zip(&downloads.join("core.zip"), out, &|rel| {
        place_lib(rel, "LICENSE", "LICENSE.voicevox_core.txt")
    })?;
    // onnxruntime: lib/<library> (the unversioned symlink is skipped; Emily loads the versioned
    // file), plus its terms and third-party notices.
    extract_tar_gz(&downloads.join("onnxruntime.tgz"), out, &|rel| {
        place_lib(rel, "TERMS.txt", "TERMS.voicevox_onnxruntime.txt").or_else(|| {
            (rel == Path::new("third-party-notices.html"))
                .then(|| PathBuf::from("lib/third-party-notices.voicevox_onnxruntime.html"))
        })
    })?;
    // Dictionary: keep its directory name.
    extract_tar_gz(&downloads.join("dict.tar.gz"), out, &|rel| {
        Some(Path::new("dict").join(DICT_NAME).join(rel))
    })?;
    for (from, to) in [("6.vvm", "voices/6.vvm"), ("TERMS.txt", "voices/TERMS.txt")] {
        let target = out.join(to);
        std::fs::copy(downloads.join(from), &target).map_err(TtsError::io(&target))?;
    }
    Ok(())
}

/// Map an archive entry (relative to its top-level directory) to its place in the install:
/// libraries in `lib/` (not import libraries), and one named text file renamed into `lib/`.
fn place_lib(rel: &Path, text_file: &str, text_dest: &str) -> Option<PathBuf> {
    if rel == Path::new(text_file) {
        return Some(Path::new("lib").join(text_dest));
    }
    let mut it = rel.components();
    match (it.next(), it.next(), it.next()) {
        (Some(Component::Normal(d)), Some(Component::Normal(f)), None) if d == "lib" => {
            let f = Path::new(f);
            // `.lib` / `.exp` are Windows link-time files; Emily only loads at run time.
            (!matches!(f.extension().and_then(|e| e.to_str()), Some("lib" | "exp")))
                .then(|| Path::new("lib").join(f))
        }
        _ => None,
    }
}

/// Strip the top-level directory of an archive path; refuse anything that could escape.
/// `Ok(None)` for the top directory itself.
fn strip_top(path: &Path) -> Result<Option<PathBuf>, TtsError> {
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
    Ok((!rel.as_os_str().is_empty()).then_some(rel))
}

type Place<'a> = &'a dyn Fn(&Path) -> Option<PathBuf>;

fn write_entry(reader: &mut impl Read, target: &Path) -> Result<(), TtsError> {
    if let Some(p) = target.parent() {
        std::fs::create_dir_all(p).map_err(TtsError::io(p))?;
    }
    let mut f = std::fs::File::create(target).map_err(TtsError::io(target))?;
    std::io::copy(reader, &mut f).map_err(TtsError::io(target))?;
    Ok(())
}

fn extract_zip(archive: &Path, out: &Path, place: Place<'_>) -> Result<(), TtsError> {
    let bundle = |e: &dyn std::fmt::Display| TtsError::Bundle(format!("reading zip: {e}"));
    let file = std::fs::File::open(archive).map_err(TtsError::io(archive))?;
    let mut zip = zip::ZipArchive::new(std::io::BufReader::new(file)).map_err(|e| bundle(&e))?;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(|e| bundle(&e))?;
        if entry.is_dir() || entry.is_symlink() {
            continue;
        }
        let Some(path) = entry.enclosed_name() else {
            return Err(TtsError::Bundle("unsafe path in zip archive".into()));
        };
        let Some(rel) = strip_top(&path)? else {
            continue;
        };
        if let Some(dest) = place(&rel) {
            write_entry(&mut entry, &out.join(dest))?;
        }
    }
    Ok(())
}

fn extract_tar_gz(archive: &Path, out: &Path, place: Place<'_>) -> Result<(), TtsError> {
    let bundle = |e: std::io::Error| TtsError::Bundle(format!("reading archive: {e}"));
    let file = std::fs::File::open(archive).map_err(TtsError::io(archive))?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(std::io::BufReader::new(file)));
    for entry in tar.entries().map_err(bundle)? {
        let mut entry = entry.map_err(bundle)?;
        if !entry.header().entry_type().is_file() {
            continue; // directories are created on demand; symlinks and pax headers are skipped
        }
        let path = entry.path().map_err(bundle)?.into_owned();
        let Some(rel) = strip_top(&path)? else {
            continue;
        };
        if let Some(dest) = place(&rel) {
            write_entry(&mut entry, &out.join(dest))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let mut w = zip::ZipWriter::new(std::fs::File::create(path).expect("create"));
        for (name, data) in entries {
            w.start_file(*name, zip::write::SimpleFileOptions::default())
                .expect("start");
            w.write_all(data).expect("write");
        }
        w.finish().expect("finish");
    }

    fn write_tgz(path: &Path, entries: &[(&str, &[u8])]) {
        let enc = flate2::write::GzEncoder::new(
            std::fs::File::create(path).expect("create"),
            flate2::Compression::fast(),
        );
        let mut b = tar::Builder::new(enc);
        for (name, data) in entries {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            b.append_data(&mut h, name, *data).expect("append");
        }
        b.into_inner().expect("tar").finish().expect("gz");
    }

    /// A fake set of downloads shaped like the real archives.
    fn fake_downloads(dir: &Path) {
        write_zip(
            &dir.join("core.zip"),
            &[
                ("voicevox_core-x/lib/", b""),
                (&format!("voicevox_core-x/lib/{CORE_LIB}"), b"core"),
                ("voicevox_core-x/lib/voicevox_core.lib", b"import lib"),
                ("voicevox_core-x/LICENSE", b"mit"),
                ("voicevox_core-x/include/voicevox_core.h", b"header"),
            ],
        );
        write_tgz(
            &dir.join("onnxruntime.tgz"),
            &[
                (&format!("ort-x/lib/{ORT_LIB}"), b"ort"),
                ("ort-x/TERMS.txt", b"terms"),
                ("ort-x/VERSION_NUMBER", b"1"),
            ],
        );
        let dict: Vec<(String, &[u8])> = ["sys.dic", "unk.dic", "char.bin", "matrix.bin"]
            .iter()
            .map(|f| (format!("{DICT_NAME}/{f}"), b"d".as_slice()))
            .collect();
        let dict: Vec<(&str, &[u8])> = dict.iter().map(|(n, d)| (n.as_str(), *d)).collect();
        write_tgz(&dir.join("dict.tar.gz"), &dict);
        std::fs::write(dir.join("6.vvm"), b"vvm").expect("vvm");
        std::fs::write(dir.join("TERMS.txt"), b"voice terms").expect("terms");
    }

    #[test]
    fn nothing_is_installed_in_an_empty_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(!is_installed(dir.path()));
        let missing = missing_files(&dir.path().join(ID));
        assert!(missing.iter().any(|m| m.contains("sys.dic")), "{missing:?}");
        assert!(missing.contains(&"voices/*.vvm".to_owned()));
    }

    #[test]
    fn sizes_add_up_on_a_supported_platform() {
        if let Some(b) = build() {
            assert_eq!(
                total_size(),
                b.core_size + b.ort_size + DICT_SIZE + VVM_SIZE + TERMS_SIZE
            );
            assert!(b.core_url.ends_with("-0.17.1.zip"));
            assert!(b.ort_url.ends_with("-1.17.3.tgz"));
        } else {
            assert_eq!(total_size(), 0);
        }
    }

    #[test]
    fn installs_atomically_with_licences_next_to_the_libraries() {
        if build().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let downloads = tmp.path().join("dl");
        std::fs::create_dir(&downloads).expect("dl");
        fake_downloads(&downloads);
        let dest = tmp.path().join(ID);
        install_from(&downloads, &dest).expect("install");
        assert!(is_installed(tmp.path()), "{:?}", missing_files(&dest));
        assert_eq!(std::fs::read(core_lib(&dest)).expect("core"), b"core");
        assert!(dest.join("lib/LICENSE.voicevox_core.txt").is_file());
        assert!(dest.join("lib/TERMS.voicevox_onnxruntime.txt").is_file());
        assert!(dest.join("voices/TERMS.txt").is_file());
        assert!(!dest.join("lib/voicevox_core.lib").exists());
        assert!(!dest.join("lib/VERSION_NUMBER").exists());
        assert!(!parent_has_staging(tmp.path()));
        // Installing again over an existing install replaces it.
        install_from(&downloads, &dest).expect("reinstall");
        assert!(is_installed(tmp.path()));
    }

    fn parent_has_staging(p: &Path) -> bool {
        p.join(".voicevox.installing").exists()
    }

    #[test]
    fn a_bad_archive_leaves_no_install_and_no_staging() {
        if build().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let downloads = tmp.path().join("dl");
        std::fs::create_dir(&downloads).expect("dl");
        fake_downloads(&downloads);
        // The onnxruntime archive lacks the library.
        write_tgz(
            &downloads.join("onnxruntime.tgz"),
            &[("ort-x/TERMS.txt", b"t")],
        );
        let dest = tmp.path().join(ID);
        let err = install_from(&downloads, &dest).expect_err("must fail");
        assert!(err.to_string().contains("missing"), "{err}");
        assert!(!dest.exists());
        assert!(!parent_has_staging(tmp.path()));
    }

    #[test]
    fn unsafe_archive_paths_are_refused() {
        assert!(strip_top(Path::new("top/../../evil")).is_err());
        assert!(strip_top(Path::new("/abs/path")).is_err());
        assert_eq!(strip_top(Path::new("top/")).expect("ok"), None);
        assert_eq!(
            strip_top(Path::new("top/lib/x")).expect("ok"),
            Some(PathBuf::from("lib/x"))
        );
    }

    #[test]
    fn lib_placement_skips_import_libraries() {
        assert_eq!(
            place_lib(Path::new("lib/a.dll"), "LICENSE", "L.txt"),
            Some(PathBuf::from("lib/a.dll"))
        );
        assert_eq!(place_lib(Path::new("lib/a.lib"), "LICENSE", "L.txt"), None);
        assert_eq!(
            place_lib(Path::new("LICENSE"), "LICENSE", "L.txt"),
            Some(PathBuf::from("lib/L.txt"))
        );
        assert_eq!(
            place_lib(Path::new("include/x.h"), "LICENSE", "L.txt"),
            None
        );
    }
}
