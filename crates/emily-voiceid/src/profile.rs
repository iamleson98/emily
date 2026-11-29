//! The enrolled voice profile: one averaged voice print, stored as a private JSON file.
//!
//! This is personal biometric data. The file is readable only by the user (mode 0600), is never
//! logged, and lives in the data folder, never in the project.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::error::VoiceIdError;
use crate::model::{VoiceModel, cosine, normalised};
use crate::models::MODEL_ID;

/// Current file format version.
pub const PROFILE_VERSION: u32 = 1;
/// A clip that scores below this against the other clips is an outlier (re-record it).
pub const OUTLIER_BELOW: f32 = 0.45;
/// Fewest clips a profile is built from.
pub const MIN_CLIPS: usize = 3;

/// The user's voice print.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct VoiceProfile {
    /// File format version.
    pub version: u32,
    /// Id of the model that made the embedding.
    pub model: String,
    /// The averaged, unit-length voice print.
    pub embedding: Vec<f32>,
    /// How many clips it was built from.
    pub clips: u32,
    /// When it was made (RFC 3339, UTC).
    pub created: String,
}

// Never print the voice print.
impl std::fmt::Debug for VoiceProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VoiceProfile")
            .field("version", &self.version)
            .field("model", &self.model)
            .field("embedding_len", &self.embedding.len())
            .field("clips", &self.clips)
            .field("created", &self.created)
            .finish()
    }
}

impl VoiceProfile {
    /// Is this profile usable with `model`?
    pub fn check_model(&self, model: &VoiceModel) -> Result<(), VoiceIdError> {
        if self.version != PROFILE_VERSION {
            return Err(VoiceIdError::Profile(format!(
                "unknown profile version {}",
                self.version
            )));
        }
        if self.model != MODEL_ID {
            return Err(VoiceIdError::Profile(format!(
                "the profile was made with another voice model ({}); enroll again",
                self.model
            )));
        }
        if self.embedding.len() != model.dim() {
            return Err(VoiceIdError::Profile(format!(
                "the profile has {} numbers but the model gives {}; enroll again",
                self.embedding.len(),
                model.dim()
            )));
        }
        Ok(())
    }

    /// Save to `path` atomically (temporary file, then rename), readable only by the user.
    pub fn save(&self, path: &Path) -> Result<(), VoiceIdError> {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(VoiceIdError::io(parent))?;
        let mut tmp_name = path.as_os_str().to_owned();
        tmp_name.push(".tmp");
        let tmp = PathBuf::from(tmp_name);
        let json = serde_json::to_vec(self)
            .map_err(|e| VoiceIdError::Profile(format!("could not write the profile: {e}")))?;
        let write = || -> std::io::Result<()> {
            let _ = std::fs::remove_file(&tmp);
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            // Readable only by the user. On Windows the profile folder (under the user's own
            // AppData) already has an ACL that keeps other users out, so nothing is needed.
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut f = options.open(&tmp)?;
            f.write_all(&json)?;
            f.sync_all()
        };
        if let Err(e) = write() {
            let _ = std::fs::remove_file(&tmp);
            return Err(VoiceIdError::io(&tmp)(e));
        }
        std::fs::rename(&tmp, path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            VoiceIdError::io(path)(e)
        })
    }

    /// Load the profile at `path`; `Ok(None)` when there is none.
    pub fn load(path: &Path) -> Result<Option<Self>, VoiceIdError> {
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(VoiceIdError::io(path)(e)),
        };
        let profile: Self = serde_json::from_slice(&bytes).map_err(|e| {
            VoiceIdError::Profile(format!(
                "{} is not a valid voice profile: {e}",
                path.display()
            ))
        })?;
        if profile.embedding.is_empty() || profile.embedding.iter().any(|x| !x.is_finite()) {
            return Err(VoiceIdError::Profile(
                "the voice profile has no usable voice print".into(),
            ));
        }
        Ok(Some(profile))
    }

    /// Delete the profile at `path`. Returns whether there was one.
    pub fn delete(path: &Path) -> Result<bool, VoiceIdError> {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(VoiceIdError::io(path)(e)),
        }
    }
}

/// Where the profile lives: `<data dir>/voice_profile.json`.
pub fn profile_path() -> Result<PathBuf, VoiceIdError> {
    Ok(emily_core::paths::data_dir()?.join("voice_profile.json"))
}

/// When the profile file last changed (`None` when there is none), so a running app can reload
/// after a new enrollment.
pub fn profile_modified() -> Option<SystemTime> {
    std::fs::metadata(profile_path().ok()?)
        .and_then(|m| m.modified())
        .ok()
}

/// Build a profile from the clips' embeddings: the mean of the normalised embeddings, renormalised.
/// Also returns each clip's score against the mean of the *other* clips; clips scoring below
/// [`OUTLIER_BELOW`] are outliers the caller should re-record (see [`outliers`]).
pub fn build_profile(embeddings: &[Vec<f32>]) -> Result<(VoiceProfile, Vec<f32>), VoiceIdError> {
    if embeddings.len() < MIN_CLIPS {
        return Err(VoiceIdError::NotEnoughClips {
            got: embeddings.len(),
            need: MIN_CLIPS,
        });
    }
    let dim = embeddings[0].len();
    let units: Vec<Vec<f32>> = embeddings
        .iter()
        .map(|e| {
            if e.len() != dim {
                return None;
            }
            normalised(e.clone())
        })
        .collect::<Option<_>>()
        .ok_or_else(|| {
            VoiceIdError::Profile("the clips have different or empty voice prints".into())
        })?;

    let mut sum = vec![0.0f32; dim];
    for u in &units {
        for (s, x) in sum.iter_mut().zip(u) {
            *s += x;
        }
    }
    let scores = units
        .iter()
        .map(|u| {
            let others: Vec<f32> = sum.iter().zip(u).map(|(s, x)| s - x).collect();
            cosine(u, &others)
        })
        .collect();
    let embedding = normalised(sum)
        .ok_or_else(|| VoiceIdError::Profile("the clips cancel each other out".into()))?;
    let profile = VoiceProfile {
        version: PROFILE_VERSION,
        model: MODEL_ID.to_owned(),
        embedding,
        clips: u32::try_from(units.len()).unwrap_or(u32::MAX),
        created: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    };
    Ok((profile, scores))
}

/// Indexes of the clips whose score is below [`OUTLIER_BELOW`].
pub fn outliers(scores: &[f32]) -> Vec<usize> {
    scores
        .iter()
        .enumerate()
        .filter(|(_, s)| **s < OUTLIER_BELOW)
        .map(|(i, _)| i)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(angle: f32) -> Vec<f32> {
        vec![angle.cos(), angle.sin(), 0.0]
    }

    #[test]
    fn profile_is_the_renormalised_mean_and_scores_are_against_the_others() {
        let clips = [unit(0.0), unit(0.2), unit(-0.2), unit(1.4)];
        let (p, scores) = build_profile(&clips).expect("profile");
        assert_eq!(p.clips, 4);
        assert_eq!(p.model, MODEL_ID);
        let norm: f32 = p.embedding.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-5);
        assert!(p.embedding[1] > 0.0, "pulled toward the outlier");
        assert_eq!(scores.len(), 4);
        assert!(
            scores[0] > 0.9 && scores[1] > 0.9 && scores[2] > 0.7,
            "{scores:?}"
        );
        assert!(
            scores[3] < scores[0],
            "the odd one scores lowest: {scores:?}"
        );
    }

    #[test]
    fn outliers_are_found() {
        let orthogonal = vec![0.0, 0.0, 1.0];
        let (_, scores) =
            build_profile(&[unit(0.0), unit(0.05), unit(-0.05), orthogonal]).expect("profile");
        assert_eq!(outliers(&scores), vec![3]);
        assert!(outliers(&[0.9, 0.5, 0.44]).contains(&2));
        assert!(outliers(&[0.9, 0.45]).is_empty());
    }

    #[test]
    fn bad_input_is_an_error() {
        assert!(matches!(
            build_profile(&[unit(0.0), unit(0.1)]),
            Err(VoiceIdError::NotEnoughClips { got: 2, need: 3 })
        ));
        assert!(build_profile(&[unit(0.0), unit(0.1), vec![1.0, 0.0]]).is_err());
        assert!(build_profile(&[unit(0.0), unit(0.1), vec![0.0, 0.0, 0.0]]).is_err());
    }

    #[test]
    fn save_load_delete_roundtrip_with_private_mode() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("sub/voice_profile.json");
        assert_eq!(VoiceProfile::load(&path).expect("none"), None);
        let (p, _) = build_profile(&[unit(0.0), unit(0.1), unit(0.2)]).expect("profile");
        p.save(&path).expect("save");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).expect("meta").permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(VoiceProfile::load(&path).expect("load"), Some(p.clone()));
        // Saving again replaces it, and leaves no temporary file.
        p.save(&path).expect("save again");
        let names: Vec<_> = std::fs::read_dir(path.parent().expect("parent"))
            .expect("ls")
            .map(|e| e.expect("e").file_name())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");
        assert!(VoiceProfile::delete(&path).expect("delete"));
        assert!(!VoiceProfile::delete(&path).expect("again"));
    }

    #[test]
    fn broken_files_are_errors_and_debug_hides_the_embedding() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("p.json");
        std::fs::write(&path, b"not json").expect("w");
        assert!(matches!(
            VoiceProfile::load(&path),
            Err(VoiceIdError::Profile(_))
        ));
        std::fs::write(
            &path,
            br#"{"version":1,"model":"x","embedding":[],"clips":1,"created":"t"}"#,
        )
        .expect("w");
        assert!(VoiceProfile::load(&path).is_err());
        let (p, _) = build_profile(&[unit(0.0), unit(0.1), unit(0.2)]).expect("profile");
        let shown = format!("{p:?}");
        assert!(
            shown.contains("embedding_len") && !shown.contains("0.99"),
            "{shown}"
        );
    }
}
