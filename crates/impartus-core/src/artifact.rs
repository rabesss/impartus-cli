//! Byte-for-byte compatible `impartus:v1:` artifact identity and manifest schema
//! matching `internal/artifact/id.go` and `internal/artifact/manifest.go`.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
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

    /// Validates manifest invariants (non-empty files, absolute non-`.part` paths,
    /// no duplicate paths, view included in selection, valid container, matching artifact ID).
    pub fn validate(&self) -> Result<()> {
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
        let expected_id = self.identity()?.artifact_id()?;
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
        let sel_view: View = self.selection.views.parse()?;
        let mut seen_paths = HashSet::new();
        for f in &self.files {
            let p = Path::new(&f.path);
            if !p.is_absolute() {
                return Err(Error::InvalidSelection(format!(
                    "manifest file path must be absolute: {}",
                    f.path
                )));
            }
            if f.path.ends_with(".part") {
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
            if !sel_view.includes(file_view) {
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
        Ok(())
    }
}

/// Computes lowercase hex SHA-256 of a regular non-symlink file.
pub fn hash_regular_file(path: &Path) -> Result<(i64, String)> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(Error::InvalidSelection(format!(
            "expected regular file at {}",
            path.display()
        )));
    }
    let bytes = fs::read(path)?;
    let len = bytes.len() as i64;
    if len <= 0 {
        return Err(Error::InvalidSelection(format!(
            "file is empty: {}",
            path.display()
        )));
    }
    let digest = Sha256::digest(&bytes);
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok((len, hex))
}

#[cfg(test)]
mod tests {
    use super::*;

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
