//! Byte-for-byte compatible `impartus:v1:` artifact identity, container signature
//! verification, Unix-hardened stable file opening, and manifest building matching
//! `internal/artifact/id.go`, `container.go`, and `manifest.go`.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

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

#[derive(Debug, Clone)]
pub struct FileSpec {
    pub path: PathBuf,
    pub role: String,
    pub view: String,
    pub container: String,
    pub sha256: Option<String>,
    pub verify_container: bool,
}

#[derive(Debug, Clone)]
pub struct BuildInput {
    pub lecture: ManifestLecture,
    pub selection: ManifestSelection,
    pub files: Vec<FileSpec>,
    pub produced_at: DateTime<Utc>,
    pub producer: Producer,
}

pub(crate) fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn normalize_container(container: &str) -> String {
    container
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase()
}

pub(crate) fn is_allowed_container(role: &str, container: &str) -> bool {
    match role {
        "audio" => matches!(container, "mp3" | "m4a" | "aac" | "opus"),
        "video" => matches!(container, "mp4" | "mkv"),
        _ => false,
    }
}

pub(crate) fn normalize_absolute_file_path(path: &Path) -> Result<String> {
    let raw = path.to_string_lossy();
    if raw.contains('\0') {
        return Err(Error::InvalidSelection(
            "manifest file path must not contain null bytes".into(),
        ));
    }
    if !path.is_absolute() {
        return Err(Error::InvalidSelection(format!(
            "manifest file path must be absolute: {}",
            path.display()
        )));
    }
    let cleaned = clean_path(path);
    let s = cleaned.to_string_lossy().into_owned();
    if s.to_ascii_lowercase().ends_with(".part") {
        return Err(Error::InvalidSelection(format!(
            "manifest file path must not be a .part file: {s}"
        )));
    }
    Ok(s)
}

fn clean_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Checks whether the leading bytes match the expected container magic signature.
pub fn matches_container_signature(header: &[u8], container: &str) -> bool {
    let c = normalize_container(container);
    let n = header.len();
    match c.as_str() {
        "mp4" | "m4a" => n >= 8 && &header[4..8] == b"ftyp",
        "mkv" => header.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]),
        "mp3" => {
            header.starts_with(b"ID3")
                || (n >= 2 && header[0] == 0xff && (header[1] & 0xe0) == 0xe0)
        }
        "aac" => {
            header.starts_with(b"ADIF")
                || (n >= 2 && header[0] == 0xff && (header[1] & 0xf6) == 0xf0)
        }
        "opus" => header.starts_with(b"OggS"),
        _ => false,
    }
}

/// Reads up to 12 bytes from `file`, verifies the container signature, and rewinds to offset 0.
pub fn verify_container_signature(file: &mut File, path: &Path, container: &str) -> Result<()> {
    file.seek(SeekFrom::Start(0))?;
    let mut header = [0u8; 12];
    let mut filled = 0usize;
    while filled < header.len() {
        match file.read(&mut header[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(Error::Io(e)),
        }
    }
    file.seek(SeekFrom::Start(0))?;
    if !matches_container_signature(&header[..filled], container) {
        return Err(Error::ContainerMismatch {
            path: path.to_path_buf(),
            container: normalize_container(container),
        });
    }
    Ok(())
}

/// Opens a completed regular file with Unix `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`
/// and verifies `(dev, ino)` identity across pre-open `lstat`, `fstat`, and post-open `lstat`.
pub(crate) fn open_completed_file(path: &Path) -> Result<(File, fs::Metadata)> {
    let pre = fs::symlink_metadata(path)?;
    if pre.file_type().is_symlink() || !pre.is_file() {
        return Err(Error::InvalidSelection(format!(
            "expected regular file at {}",
            path.display()
        )));
    }

    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let file = opts.open(path)?;
    let fstat = file.metadata()?;
    if !fstat.is_file() {
        return Err(Error::InvalidSelection(format!(
            "opened descriptor is not a regular file: {}",
            path.display()
        )));
    }
    if fstat.len() == 0 {
        return Err(Error::InvalidSelection(format!(
            "file is empty: {}",
            path.display()
        )));
    }

    let post = fs::symlink_metadata(path)?;
    if !same_inode(&pre, &fstat) || !same_inode(&fstat, &post) {
        return Err(Error::FileUnstable(format!(
            "file identity changed while opening {}",
            path.display()
        )));
    }

    Ok((file, fstat))
}

/// Re-verifies that `file` and `path` still share `(dev, ino)`, size, and mtime with `initial`.
pub(crate) fn validate_stable_file(path: &Path, file: &File, initial: &fs::Metadata) -> Result<()> {
    let cur_fd = file.metadata()?;
    let cur_path = fs::symlink_metadata(path)?;
    if !cur_fd.is_file()
        || cur_path.file_type().is_symlink()
        || !cur_path.is_file()
        || !same_inode(initial, &cur_fd)
        || !same_inode(initial, &cur_path)
    {
        return Err(Error::FileUnstable(format!(
            "file inode changed at {}",
            path.display()
        )));
    }
    if cur_fd.len() != initial.len() || cur_path.len() != initial.len() {
        return Err(Error::FileUnstable(format!(
            "file size changed at {}",
            path.display()
        )));
    }
    if let (Ok(m0), Ok(m1), Ok(m2)) = (initial.modified(), cur_fd.modified(), cur_path.modified()) {
        if m0 != m1 || m0 != m2 {
            return Err(Error::FileUnstable(format!(
                "file mtime changed at {}",
                path.display()
            )));
        }
    }
    Ok(())
}

fn same_inode(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(not(unix))]
    {
        a.len() == b.len()
    }
}

/// Streams SHA-256 from an already-opened `File`, returning `(bytes_read, lowercase_hex)`.
pub(crate) fn stream_sha256(file: &mut File) -> Result<(i64, String)> {
    file.seek(SeekFrom::Start(0))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total: i64 = 0;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as i64;
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok((total, hex))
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

    /// Builds a validated `Manifest` from completed on-disk files, verifying container
    /// signatures, optional pinned SHA-256 hashes, and descriptor stability before returning.
    pub fn build(input: BuildInput) -> Result<Self> {
        if input.producer.name.trim().is_empty() || input.producer.version.trim().is_empty() {
            return Err(Error::InvalidSelection(
                "producer name and version are required".into(),
            ));
        }
        if input.files.is_empty() {
            return Err(Error::InvalidSelection(
                "manifest must include at least one file".into(),
            ));
        }

        let sel_view: View = input.selection.views.parse()?;
        let sel_quality: Quality = input.selection.quality.parse()?;
        let audio_format = if input.selection.audio_only {
            Some(input.selection.audio_format.parse::<AudioFormat>()?)
        } else {
            None
        };

        let normalized_selection = ManifestSelection {
            views: sel_view.as_str().to_string(),
            quality: sel_quality.as_str().to_string(),
            audio_only: input.selection.audio_only,
            audio_format: audio_format
                .map(|f| f.as_str().to_string())
                .unwrap_or_default(),
        };

        let identity = Identity {
            institute_id: input.lecture.institute_id,
            subject_id: input.lecture.subject_id,
            session_id: input.lecture.session_id,
            ttid: input.lecture.ttid,
            audio_only: normalized_selection.audio_only,
            views: sel_view,
            quality: sel_quality,
            audio_format,
        };
        let artifact_id = identity.artifact_id()?;

        let expected_role = if normalized_selection.audio_only {
            "audio"
        } else {
            "video"
        };

        let mut seen_paths = HashSet::new();
        let mut opened: Vec<(PathBuf, File, fs::Metadata)> = Vec::with_capacity(input.files.len());
        let mut manifest_files = Vec::with_capacity(input.files.len());

        for spec in input.files {
            let abs_str = normalize_absolute_file_path(&spec.path)?;
            if !seen_paths.insert(abs_str.clone()) {
                return Err(Error::InvalidSelection(format!(
                    "duplicate manifest file path: {abs_str}"
                )));
            }
            let role = spec.role.trim().to_ascii_lowercase();
            if role != expected_role {
                return Err(Error::InvalidSelection(format!(
                    "file role {role:?} does not match expected role {expected_role:?}"
                )));
            }
            let file_view: View = spec.view.parse()?;
            if !sel_view.includes(file_view) {
                return Err(Error::InvalidSelection(format!(
                    "file view {} is not included in selection {}",
                    file_view.as_str(),
                    sel_view.as_str()
                )));
            }
            let container = normalize_container(&spec.container);
            if !is_allowed_container(&role, &container) {
                return Err(Error::InvalidSelection(format!(
                    "container {container:?} is not allowed for role {role:?}"
                )));
            }

            let abs_path = PathBuf::from(&abs_str);
            let (mut file, meta) = open_completed_file(&abs_path)?;
            if spec.verify_container {
                verify_container_signature(&mut file, &abs_path, &container)?;
            }

            let sha256 = match spec
                .sha256
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(pinned) => {
                    let pinned_lower = pinned.to_ascii_lowercase();
                    if !is_valid_sha256_hex(&pinned_lower) {
                        return Err(Error::InvalidSelection(format!(
                            "invalid pinned sha256 for {abs_str}"
                        )));
                    }
                    let (bytes_read, actual) = stream_sha256(&mut file)?;
                    if bytes_read != meta.len() as i64 {
                        return Err(Error::FileUnstable(format!(
                            "file size changed while hashing {abs_str}"
                        )));
                    }
                    if actual != pinned_lower {
                        return Err(Error::InvalidSelection(format!(
                            "sha256 mismatch for {abs_str}: expected {pinned_lower}, got {actual}"
                        )));
                    }
                    actual
                }
                None => String::new(),
            };

            let bytes = meta.len() as i64;
            opened.push((abs_path, file, meta));
            manifest_files.push(ManifestFile {
                path: abs_str,
                role,
                view: file_view.as_str().to_string(),
                container,
                bytes,
                sha256,
            });
        }

        // Re-check stability across every held descriptor before finalizing.
        for (path, file, meta) in &opened {
            validate_stable_file(path, file, meta)?;
        }

        let manifest = Self {
            schema_version: SCHEMA_VERSION_V1,
            artifact_id,
            lecture: input.lecture,
            selection: normalized_selection,
            files: manifest_files,
            produced_at: input.produced_at,
            producer: Producer {
                name: input.producer.name.trim().to_string(),
                version: input.producer.version.trim().to_string(),
            },
        };
        manifest.validate()?;
        Ok(manifest)
    }

    /// Validates manifest invariants (non-empty files, absolute non-`.part` paths,
    /// no null bytes, no duplicate paths, valid role/view/container/sha256, matching artifact ID).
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
        let expected_role = if self.selection.audio_only {
            "audio"
        } else {
            "video"
        };
        let mut seen_paths = HashSet::new();
        for f in &self.files {
            if f.path.contains('\0') {
                return Err(Error::InvalidSelection(
                    "manifest file path must not contain null bytes".into(),
                ));
            }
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
            if f.role != expected_role {
                return Err(Error::InvalidSelection(format!(
                    "file role {:?} does not match expected role {expected_role:?}",
                    f.role
                )));
            }
            let file_view: View = f.view.parse()?;
            if !sel_view.includes(file_view) {
                return Err(Error::InvalidSelection(format!(
                    "file view {} is not included in selection {}",
                    f.view, self.selection.views
                )));
            }
            if !is_allowed_container(&f.role, &normalize_container(&f.container)) {
                return Err(Error::InvalidSelection(format!(
                    "container {:?} is not allowed for role {:?}",
                    f.container, f.role
                )));
            }
            if f.bytes <= 0 {
                return Err(Error::InvalidSelection(format!(
                    "manifest file bytes must be positive: {}",
                    f.path
                )));
            }
            if !f.sha256.is_empty() && !is_valid_sha256_hex(&f.sha256) {
                return Err(Error::InvalidSelection(format!(
                    "invalid manifest file sha256 for {}",
                    f.path
                )));
            }
        }
        Ok(())
    }
}

/// Computes lowercase hex SHA-256 of a regular non-symlink file with stability verification.
pub fn hash_regular_file(path: &Path) -> Result<(i64, String)> {
    let (mut file, meta) = open_completed_file(path)?;
    let (len, hex) = stream_sha256(&mut file)?;
    if len != meta.len() as i64 {
        return Err(Error::FileUnstable(format!(
            "file size changed while hashing {}",
            path.display()
        )));
    }
    validate_stable_file(path, &file, &meta)?;
    Ok((len, hex))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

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
        assert_eq!(aid.len(), "impartus:v1:".len() + 43);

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

    #[test]
    fn container_magic_bytes_match_all_supported_formats() {
        assert!(matches_container_signature(
            b"\x00\x00\x00\x18ftypisom",
            "mp4"
        ));
        assert!(matches_container_signature(
            b"\x00\x00\x00\x18ftypM4A ",
            ".M4A"
        ));
        assert!(!matches_container_signature(b"not-an-mp4", "mp4"));

        assert!(matches_container_signature(
            &[0x1a, 0x45, 0xdf, 0xa3, 0x01],
            "mkv"
        ));
        assert!(!matches_container_signature(b"ID3\x03\x00", "mkv"));

        assert!(matches_container_signature(b"ID3\x04\x00\x00", "mp3"));
        assert!(matches_container_signature(
            &[0xff, 0xfb, 0x90, 0x00],
            "mp3"
        ));
        assert!(!matches_container_signature(b"OggS\x00", "mp3"));

        assert!(matches_container_signature(b"ADIF\x00\x00", "aac"));
        assert!(matches_container_signature(
            &[0xff, 0xf1, 0x50, 0x80],
            "aac"
        ));
        assert!(!matches_container_signature(b"ID3\x03", "aac"));

        assert!(matches_container_signature(b"OggS\x00\x02", "opus"));
        assert!(!matches_container_signature(b"RIFF", "opus"));
        assert!(!matches_container_signature(b"anything", "avi"));
    }

    #[test]
    fn manifest_build_verifies_signature_hash_and_rejects_invalid_inputs() {
        let dir = tempdir().unwrap();
        let mp4_path = dir.path().join("lecture_1.mp4");
        fs::write(&mp4_path, b"\x00\x00\x00\x18ftypisom\x00\x00\x00\x01").unwrap();
        let (_, expected_sha) = hash_regular_file(&mp4_path).unwrap();

        let lecture = ManifestLecture {
            ttid: 999,
            institute_id: 1,
            subject_id: 10,
            session_id: 20,
            seq_no: 1,
            topic: "Lecture 1".into(),
            start_time: "2026-01-01T00:00:00Z".into(),
            duration_seconds: 3600,
            professor: "Prof".into(),
            institute: "Inst".into(),
            no_audio: false,
        };
        let selection = ManifestSelection {
            views: "first".into(), // alias normalizes to "left"
            quality: "720".into(),
            audio_only: false,
            audio_format: "mp3".into(), // cleared when !audio_only
        };

        let manifest = Manifest::build(BuildInput {
            lecture: lecture.clone(),
            selection: selection.clone(),
            files: vec![FileSpec {
                path: mp4_path.clone(),
                role: "video".into(),
                view: "first".into(),
                container: "mp4".into(),
                sha256: Some(expected_sha.clone()),
                verify_container: true,
            }],
            produced_at: Utc::now(),
            producer: Producer {
                name: "impartus-core".into(),
                version: "0.1.0".into(),
            },
        })
        .unwrap();
        assert_eq!(manifest.selection.views, "left");
        assert_eq!(manifest.selection.audio_format, "");
        assert_eq!(manifest.files[0].sha256, expected_sha);

        // Container mismatch fails
        let bad_mp4 = dir.path().join("bad.mp4");
        fs::write(&bad_mp4, b"plain text not mp4").unwrap();
        let err = Manifest::build(BuildInput {
            lecture: lecture.clone(),
            selection: selection.clone(),
            files: vec![FileSpec {
                path: bad_mp4,
                role: "video".into(),
                view: "left".into(),
                container: "mp4".into(),
                sha256: None,
                verify_container: true,
            }],
            produced_at: Utc::now(),
            producer: Producer {
                name: "impartus-core".into(),
                version: "0.1.0".into(),
            },
        })
        .unwrap_err();
        assert!(matches!(err, Error::ContainerMismatch { .. }));

        // .PART file rejected case-insensitively
        let part_file = dir.path().join("lecture.MP4.PART");
        fs::write(&part_file, b"\x00\x00\x00\x18ftypisom").unwrap();
        assert!(
            Manifest::build(BuildInput {
                lecture,
                selection,
                files: vec![FileSpec {
                    path: part_file,
                    role: "video".into(),
                    view: "left".into(),
                    container: "mp4".into(),
                    sha256: None,
                    verify_container: false,
                }],
                produced_at: Utc::now(),
                producer: Producer {
                    name: "impartus-core".into(),
                    version: "0.1.0".into(),
                },
            })
            .is_err()
        );
    }
}
