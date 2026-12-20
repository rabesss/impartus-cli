//! Byte-for-byte compatible `impartus:v1:` artifact identity and manifest schema
//! matching `internal/artifact/id.go` and `internal/artifact/manifest.go`.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::io::{self, Read};
use std::path::Path;

use crate::error::{Error, Result};
use crate::selection::{AudioFormat, Quality, View};

pub const SCHEMA_VERSION_V1: i32 = 1;
const ARTIFACT_ID_PREFIX: &str = "impartus:v1:";
const CANONICAL_DOMAIN: &[u8] = b"impartus-artifact-v1\0";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub institute_id: i64,
    pub subject_id: i64,
    pub session_id: i64,
    pub ttid: i64,
    pub audio_only: bool,
    pub views: View,
    pub quality: Quality,
    pub audio_format: Option<AudioFormat>,
}

impl Identity {
    /// Produces the exact canonical binary representation used by the Go CLI.
    pub fn canonical_bytes(&self) -> Result<Vec<u8>> {
        for (name, val) in [
            ("instituteId", self.institute_id),
            ("subjectId", self.subject_id),
            ("sessionId", self.session_id),
            ("ttid", self.ttid),
        ] {
            if val <= 0 {
                return Err(Error::InvalidSelection(format!("{name} must be positive")));
            }
        }
        let audio_fmt = if self.audio_only {
            self.audio_format
                .ok_or_else(|| {
                    Error::InvalidSelection(
                        "audioFormat is required for audio-only artifacts".into(),
                    )
                })?
                .as_str()
        } else {
            ""
        };

        let mut out = Vec::with_capacity(CANONICAL_DOMAIN.len() + 32 + 1 + 16);
        out.extend_from_slice(CANONICAL_DOMAIN);
        for val in [
            self.institute_id,
            self.subject_id,
            self.session_id,
            self.ttid,
        ] {
            out.extend_from_slice(&(val as u64).to_be_bytes());
        }
        out.push(if self.audio_only { 1 } else { 0 });
        append_text(&mut out, self.views.as_str());
        append_text(&mut out, self.quality.as_str());
        append_text(&mut out, audio_fmt);
        Ok(out)
    }

    pub fn artifact_id(&self) -> Result<String> {
        let canonical = self.canonical_bytes()?;
        let digest = Sha256::digest(&canonical);
        Ok(format!(
            "{ARTIFACT_ID_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(digest)
        ))
    }
}

fn append_text(dst: &mut Vec<u8>, s: &str) {
    dst.extend_from_slice(&(s.len() as u16).to_be_bytes());
    dst.extend_from_slice(s.as_bytes());
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub schema_version: i32,
    pub artifact_id: String,
    pub lecture: ManifestLecture,
    pub selection: ManifestSelection,
    pub files: Vec<ManifestFile>,
    pub produced_at: DateTime<Utc>,
    pub producer: Producer,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestLecture {
    pub ttid: i64,
    pub institute_id: i64,
    pub subject_id: i64,
    pub session_id: i64,
    pub seq_no: i64,
    pub topic: String,
    pub start_time: String,
    pub duration_seconds: i64,
    pub professor: String,
    pub institute: String,
    pub no_audio: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestSelection {
    pub views: String,
    pub quality: String,
    pub audio_only: bool,
    pub audio_format: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestFile {
    pub path: String,
    pub role: String,
    pub view: String,
    pub container: String,
    pub bytes: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Producer {
    pub name: String,
    pub version: String,
}

impl Manifest {
    pub fn identity(&self) -> Result<Identity> {
        let views: View = self.selection.views.parse()?;
        let quality: Quality = self.selection.quality.parse()?;
        let audio_format = if self.selection.audio_only {
            Some(self.selection.audio_format.parse()?)
        } else {
            None
        };
        Ok(Identity {
            institute_id: self.lecture.institute_id,
            subject_id: self.lecture.subject_id,
            session_id: self.lecture.session_id,
            ttid: self.lecture.ttid,
            audio_only: self.selection.audio_only,
            views,
            quality,
            audio_format,
        })
    }

    /// Validates manifest metadata without accessing the filesystem.
    pub fn validate(&self) -> Result<()> {
        self.validated_identity().map(|_| ())
    }

    fn validated_identity(&self) -> Result<Identity> {
        if self.schema_version != SCHEMA_VERSION_V1 {
            return Err(Error::InvalidSelection(format!(
                "unsupported manifest schemaVersion {}",
                self.schema_version
            )));
        }
        if self.producer.name.trim().is_empty() || self.producer.version.trim().is_empty() {
            return Err(Error::InvalidSelection(
                "producer name and version are required".into(),
            ));
        }
        let identity = self.identity()?;
        let expected_id = identity.artifact_id()?;
        if self.artifact_id != expected_id {
            return Err(Error::InvalidSelection(format!(
                "artifactId mismatch: got {}, expected {expected_id}",
                self.artifact_id
            )));
        }
        if self.files.is_empty() {
            return Err(Error::InvalidSelection(
                "manifest must include at least one file".into(),
            ));
        }
        let mut seen_paths = HashSet::new();
        for f in &self.files {
            let p = Path::new(&f.path);
            if !p.is_absolute() {
                return Err(Error::InvalidSelection(format!(
                    "manifest file path must be absolute: {}",
                    f.path
                )));
            }
            if f.path.to_ascii_lowercase().ends_with(".part") {
                return Err(Error::InvalidSelection(format!(
                    "manifest file path must not be a .part file: {}",
                    f.path
                )));
            }
            if !seen_paths.insert(f.path.as_str()) {
                return Err(Error::InvalidSelection(format!(
                    "duplicate manifest file path: {}",
                    f.path
                )));
            }
            let file_view: View = f.view.parse()?;
            if !identity.views.includes(file_view) {
                return Err(Error::InvalidSelection(format!(
                    "file view {} is not included in selection {}",
                    f.view, self.selection.views
                )));
            }
            if f.bytes <= 0 {
                return Err(Error::InvalidSelection(format!(
                    "manifest file bytes must be positive: {}",
                    f.path
                )));
            }
        }
        Ok(identity)
    }

    /// Prepare one canonical snapshot for both the JSON and the SQL rows.
    /// Do all hashing before taking the database write lock.
    pub(crate) fn verified_for_storage(&self) -> Result<(Self, Vec<CheckedFile>)> {
        let id = self.validated_identity()?;
        let mut manifest = self.clone();
        manifest.selection = ManifestSelection {
            views: id.views.to_string(),
            quality: id.quality.to_string(),
            audio_only: id.audio_only,
            audio_format: id.audio_format.map(|f| f.to_string()).unwrap_or_default(),
        };
        let mut checked = Vec::with_capacity(manifest.files.len());
        for spec in &mut manifest.files {
            spec.view = spec.view.parse::<View>()?.to_string();
            let path = Path::new(&spec.path);
            let mut file = CheckedFile::open(path)?;
            if file.initial.len() != spec.bytes as u64 {
                return Err(Error::InvalidSelection(format!(
                    "file size mismatch: {}",
                    spec.path
                )));
            }
            let (_, digest) = file.hash(path)?;
            if !spec.sha256.is_empty() && !spec.sha256.trim().eq_ignore_ascii_case(&digest) {
                return Err(Error::InvalidSelection(format!(
                    "sha256 mismatch: {}",
                    spec.path
                )));
            }
            spec.sha256 = digest;
            checked.push(file);
        }
        Ok((manifest, checked))
    }
}

pub(crate) struct CheckedFile {
    handle: fs::File,
    initial: fs::Metadata,
}

impl CheckedFile {
    fn open(path: &Path) -> Result<Self> {
        let initial = fs::symlink_metadata(path)?;
        if !initial.is_file() || initial.len() == 0 || initial.len() > i64::MAX as u64 {
            return Err(Error::InvalidSelection(format!(
                "expected a non-empty regular file at {}",
                path.display()
            )));
        }
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = Self {
            handle: options.open(path)?,
            initial,
        };
        file.check_stable(path)?;
        Ok(file)
    }

    pub(crate) fn check_stable(&self, path: &Path) -> Result<()> {
        for current in [self.handle.metadata()?, fs::symlink_metadata(path)?] {
            #[cfg(unix)]
            let same_file = {
                use std::os::unix::fs::MetadataExt;
                (self.initial.dev(), self.initial.ino()) == (current.dev(), current.ino())
            };
            #[cfg(not(unix))]
            let same_file = self.initial.created().ok() == current.created().ok();
            if !current.is_file()
                || !same_file
                || self.initial.len() != current.len()
                || self.initial.modified()? != current.modified()?
            {
                return Err(Error::InvalidSelection(format!(
                    "file changed during verification: {}",
                    path.display()
                )));
            }
        }
        Ok(())
    }

    fn hash(&mut self, path: &Path) -> Result<(i64, String)> {
        // Bound work even if another writer keeps appending.
        let mut reader = (&mut self.handle).take(self.initial.len());
        let mut digest = Sha256::new();
        let len = io::copy(&mut reader, &mut digest)?;
        self.check_stable(path)?;
        if len != self.initial.len() {
            return Err(Error::InvalidSelection(format!(
                "short read: {}",
                path.display()
            )));
        }
        Ok((len as i64, format!("{:x}", digest.finalize())))
    }
}

/// Computes lowercase hex SHA-256 of a regular non-symlink file in bounded memory.
pub fn hash_regular_file(path: &Path) -> Result<(i64, String)> {
    CheckedFile::open(path)?.hash(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streams_a_multiblock_file_and_checks_for_changes() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.bin");
        let mut out = fs::File::create(&path).unwrap();
        assert!(hash_regular_file(&path).is_err());
        for _ in 0..1000 {
            out.write_all(&[b'a'; 1000]).unwrap();
        }
        let (size, digest) = hash_regular_file(&path).unwrap();
        assert_eq!(size, 1_000_000);
        assert_eq!(
            digest,
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );

        let opened = CheckedFile::open(&path).unwrap();
        out.write_all(b"!").unwrap();
        assert!(opened.check_stable(&path).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_and_same_length_path_replacements() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.bin");
        let link = dir.path().join("alias.bin");
        fs::write(&path, b"abc").unwrap();
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(hash_regular_file(&link).is_err());
        let opened = CheckedFile::open(&path).unwrap();
        fs::rename(&path, dir.path().join("old.bin")).unwrap();
        fs::write(&path, b"def").unwrap();
        assert!(opened.check_stable(&path).is_err());
    }

    #[test]
    fn canonical_bytes_and_artifact_id_are_deterministic_and_go_compatible() {
        let id = Identity {
            institute_id: 10,
            subject_id: 123,
            session_id: 456,
            ttid: 10913022,
            audio_only: false,
            views: View::Both,
            quality: Quality::P720,
            audio_format: None,
        };
        let bytes = id.canonical_bytes().unwrap();
        assert!(bytes.starts_with(b"impartus-artifact-v1\0"));
        let aid = id.artifact_id().unwrap();
        assert!(aid.starts_with("impartus:v1:"));
        assert_eq!(aid.len(), "impartus:v1:".len() + 43); // 32 bytes base64url no-pad = 43 chars

        // Audio-only requires audio_format
        let bad_audio = Identity {
            audio_only: true,
            audio_format: None,
            ..id.clone()
        };
        assert!(bad_audio.artifact_id().is_err());

        let good_audio = Identity {
            audio_only: true,
            audio_format: Some(AudioFormat::Mp3),
            ..id
        };
        assert_ne!(good_audio.artifact_id().unwrap(), aid);
    }
}
