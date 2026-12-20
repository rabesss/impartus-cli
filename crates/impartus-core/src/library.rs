//! SQLite local lecture library backed by bundled native SQLite (`rusqlite`).
//! 100% schema-compatible with `internal/library/migrations/001_initial.sql`,
//! using UTC nanosecond `Z` timestamps and `TransactionBehavior::Immediate`.

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::{Uuid, Version};

use crate::artifact::{
    BuildInput, FileSpec, Identity, Manifest, ManifestFile, ManifestLecture, ManifestSelection,
    Producer, SCHEMA_VERSION_V1, hash_regular_file, is_allowed_container, is_valid_sha256_hex,
    normalize_absolute_file_path, normalize_container, open_completed_file, stream_sha256,
    validate_stable_file, verify_container_signature,
};
use crate::error::{Error, Result};
use crate::events::scrub_text;
use crate::selection::{AudioFormat, Quality, View};

const MIGRATION_001: &str = include_str!("migrations/001_initial.sql");
const CURRENT_SCHEMA_VERSION: i32 = 1;
const MAX_ERROR_SUMMARY_CHARS: usize = 256;

fn format_utc_nanos(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn parse_utc(raw: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| Error::InvalidConfig(format!("invalid RFC3339 timestamp {raw:?}: {e}")))
}

fn is_zero(v: &i64) -> bool {
    *v == 0
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlaybackState {
    pub artifact_id: String,
    pub position_seconds: f64,
    pub duration_seconds: f64,
    pub completed: bool,
    pub last_played_at: String,
}

/// Go's library JSON distinguishes the latest manifest from all recorded paths.
#[derive(Debug, Serialize)]
pub struct ArtifactRecord {
    pub manifest: Manifest,
    pub files: Vec<ArtifactFile>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactFile {
    #[serde(flatten)]
    pub file: ManifestFile,
    pub present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_verified_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct VerifyOptions {
    pub hash: bool,
    pub container: bool,
    pub latest_materialization: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileStatus {
    Present,
    Missing,
    NotRegular,
    SizeMismatch,
    HashMismatch,
    Unreadable,
    ContainerMismatch,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileVerification {
    pub path: String,
    pub status: FileStatus,
    pub expected_bytes: i64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub actual_bytes: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sha256: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Verification {
    pub artifact_id: String,
    pub ok: bool,
    pub checked_at: DateTime<Utc>,
    pub files: Vec<FileVerification>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobKind {
    Download,
    Watch,
}

impl JobKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Download => "download",
            Self::Watch => "watch",
        }
    }

    fn parse(raw: &str) -> Result<Self> {
        match raw {
            "download" => Ok(Self::Download),
            "watch" => Ok(Self::Watch),
            other => Err(Error::InvalidConfig(format!("unknown job kind: {other:?}"))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobStatus {
    Pending,
    Running,
    Recoverable,
    Completed,
    Failed,
    Canceled,
}

impl JobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Recoverable => "recoverable",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Canceled)
    }

    fn parse(raw: &str) -> Result<Self> {
        match raw {
            "pending" => Ok(Self::Pending),
            "running" => Ok(Self::Running),
            "recoverable" => Ok(Self::Recoverable),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "canceled" => Ok(Self::Canceled),
            other => Err(Error::InvalidConfig(format!(
                "unknown job status: {other:?}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExpectedFile {
    pub path: String,
    pub role: String,
    pub view: String,
    pub container: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExpectedArtifact {
    pub lecture: ManifestLecture,
    pub selection: ManifestSelection,
    pub files: Vec<ExpectedFile>,
    pub produced_at: DateTime<Utc>,
    pub producer: Producer,
}

impl ExpectedArtifact {
    fn normalize(mut self) -> Result<(Self, String)> {
        if self.producer.name.trim().is_empty() || self.producer.version.trim().is_empty() {
            return Err(Error::InvalidSelection(
                "expected artifact producer name and version are required".into(),
            ));
        }
        if self.files.is_empty() {
            return Err(Error::InvalidSelection(
                "expected artifact must include at least one file".into(),
            ));
        }
        let sel_view: View = self.selection.views.parse()?;
        let sel_quality: Quality = self.selection.quality.parse()?;
        let audio_format = if self.selection.audio_only {
            Some(self.selection.audio_format.parse::<AudioFormat>()?)
        } else {
            None
        };
        self.selection = ManifestSelection {
            views: sel_view.as_str().to_string(),
            quality: sel_quality.as_str().to_string(),
            audio_only: self.selection.audio_only,
            audio_format: audio_format
                .map(|f| f.as_str().to_string())
                .unwrap_or_default(),
        };
        self.producer.name = self.producer.name.trim().to_string();
        self.producer.version = self.producer.version.trim().to_string();

        let id = Identity {
            institute_id: self.lecture.institute_id,
            subject_id: self.lecture.subject_id,
            session_id: self.lecture.session_id,
            ttid: self.lecture.ttid,
            audio_only: self.selection.audio_only,
            views: sel_view,
            quality: sel_quality,
            audio_format,
        };
        let logical_artifact_id = id.artifact_id()?;

        let expected_role = if self.selection.audio_only {
            "audio"
        } else {
            "video"
        };
        let mut seen = HashSet::new();
        for f in &mut self.files {
            f.path = normalize_absolute_file_path(Path::new(&f.path))?;
            if !seen.insert(f.path.clone()) {
                return Err(Error::InvalidSelection(format!(
                    "duplicate expected file path: {}",
                    f.path
                )));
            }
            f.role = f.role.trim().to_ascii_lowercase();
            if f.role != expected_role {
                return Err(Error::InvalidSelection(format!(
                    "expected file role {:?} does not match {expected_role:?}",
                    f.role
                )));
            }
            let fv: View = f.view.parse()?;
            if !sel_view.includes(fv) {
                return Err(Error::InvalidSelection(format!(
                    "expected file view {} is not in selection {}",
                    fv.as_str(),
                    sel_view.as_str()
                )));
            }
            f.view = fv.as_str().to_string();
            f.container = normalize_container(&f.container);
            if !is_allowed_container(&f.role, &f.container) {
                return Err(Error::InvalidSelection(format!(
                    "container {:?} is not allowed for role {:?}",
                    f.container, f.role
                )));
            }
            f.sha256 = f.sha256.trim().to_ascii_lowercase();
            if !f.sha256.is_empty() && !is_valid_sha256_hex(&f.sha256) {
                return Err(Error::InvalidSelection(format!(
                    "invalid expected sha256 for {}",
                    f.path
                )));
            }
        }
        Ok((self, logical_artifact_id))
    }

    /// Rebuilds and validates the manifest from outputs that already exist on disk,
    /// matching `ExpectedArtifact.buildManifest` in `internal/library/jobs.go`.
    /// Recovery performs no network work and re-verifies container signatures.
    pub(crate) fn build_manifest(&self) -> Result<Manifest> {
        let mut files = Vec::with_capacity(self.files.len());
        for file in &self.files {
            files.push(FileSpec {
                path: PathBuf::from(&file.path),
                role: file.role.clone(),
                view: file.view.clone(),
                container: file.container.clone(),
                sha256: (!file.sha256.is_empty()).then(|| file.sha256.clone()),
                verify_container: true,
            });
        }
        Manifest::build(BuildInput {
            lecture: self.lecture.clone(),
            selection: self.selection.clone(),
            files,
            produced_at: self.produced_at,
            producer: self.producer.clone(),
        })
    }

    fn matches_manifest(&self, manifest: &Manifest) -> bool {
        if self.lecture != manifest.lecture
            || self.selection != manifest.selection
            || self.produced_at != manifest.produced_at
            || self.producer != manifest.producer
            || self.files.len() != manifest.files.len()
        {
            return false;
        }
        let mut by_path: HashMap<&str, &ExpectedFile> = HashMap::with_capacity(self.files.len());
        for ef in &self.files {
            by_path.insert(ef.path.as_str(), ef);
        }
        for mf in &manifest.files {
            let Some(ef) = by_path.get(mf.path.as_str()) else {
                return false;
            };
            if ef.role != mf.role || ef.view != mf.view || ef.container != mf.container {
                return false;
            }
            if !ef.sha256.is_empty() && ef.sha256 != mf.sha256 {
                return false;
            }
        }
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub id: String,
    pub kind: JobKind,
    pub status: JobStatus,
    pub logical_artifact_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub completed_artifact_id: String,
    pub expected: ExpectedArtifact,
    pub attempts: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error_summary: String,
    pub created_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

struct StoredFileRow {
    path: String,
    container: String,
    bytes: i64,
    sha256: String,
    persisted: bool,
}

pub struct Library {
    conn: Connection,
}

impl Library {
    /// Opens or creates `library.db` with WAL verification, foreign keys, `synchronous=FULL`,
    /// `TransactionBehavior::Immediate` migrations, and symlink/permission checks.
    pub fn open(path: &Path) -> Result<Self> {
        if !cfg!(unix) {
            return Err(Error::InvalidConfig(
                "private library state requires Unix permission checks".into(),
            ));
        }
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        prepare_private_state_dir(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
            {
                Ok(file) => file.set_permissions(fs::Permissions::from_mode(0o600))?,
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err.into()),
            }
        }
        match fs::symlink_metadata(path) {
            Ok(meta) => {
                if !meta.is_file() {
                    return Err(Error::InvalidConfig(
                        "library.db path must not be a symlink or non-regular file".into(),
                    ));
                }
                #[cfg(unix)]
                check_private_mode(&meta, 0o600, "library.db")?;
            }
            #[cfg(not(unix))]
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }

        let mut conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;

        let pre_version: i32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if pre_version > CURRENT_SCHEMA_VERSION {
            return Err(Error::InvalidConfig(format!(
                "library.db schema version {pre_version} is newer than supported version {CURRENT_SCHEMA_VERSION}"
            )));
        }

        let mode: String = conn.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            let new_mode: String =
                conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
            if !new_mode.eq_ignore_ascii_case("wal") {
                return Err(Error::InvalidConfig(format!(
                    "failed to enable WAL mode (got {new_mode:?})"
                )));
            }
        }
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "synchronous", "FULL")?;

        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: i32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version > CURRENT_SCHEMA_VERSION {
            return Err(Error::InvalidConfig(format!(
                "library.db schema version {version} is newer than supported version {CURRENT_SCHEMA_VERSION}"
            )));
        }
        if version == 0 {
            tx.execute_batch(MIGRATION_001)?;
            tx.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)?;
        }
        tx.commit()?;

        Ok(Self { conn })
    }

    /// Runs integrity and pragma verification matching `internal/library/check.go`.
    pub fn check(&self) -> Result<()> {
        let mode: String = self
            .conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(Error::InvalidConfig(format!(
                "expected journal_mode=wal, got {mode:?}"
            )));
        }
        let fk: i64 = self
            .conn
            .pragma_query_value(None, "foreign_keys", |row| row.get(0))?;
        if fk != 1 {
            return Err(Error::InvalidConfig(format!(
                "expected foreign_keys=1, got {fk}"
            )));
        }
        let sync_mode: i64 = self
            .conn
            .pragma_query_value(None, "synchronous", |row| row.get(0))?;
        if sync_mode != 2 {
            return Err(Error::InvalidConfig(format!(
                "expected synchronous=2 (FULL), got {sync_mode}"
            )));
        }

        let mut qc = self.conn.prepare("PRAGMA quick_check")?;
        let qc_rows = qc
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if qc_rows.is_empty() || qc_rows.iter().any(|r| !r.eq_ignore_ascii_case("ok")) {
            return Err(Error::InvalidConfig(format!(
                "sqlite quick_check failed: {}",
                qc_rows.join("; ")
            )));
        }

        let mut fk_stmt = self.conn.prepare("PRAGMA foreign_key_check")?;
        let fk_violations = fk_stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .count();
        if fk_violations > 0 {
            return Err(Error::InvalidConfig(format!(
                "sqlite foreign_key_check found {fk_violations} violation(s)"
            )));
        }

        let _: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM artifacts", [], |row| row.get(0))?;
        let _: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM jobs", [], |row| row.get(0))?;
        Ok(())
    }

    /// Upserts a completed manifest and all materialized file rows atomically.
    /// Recheck all current files and materialize missing digests before taking
    /// the write lock. A supplied digest is a pin, not evidence of presence.
    pub fn record_manifest(&mut self, manifest: &Manifest) -> Result<()> {
        manifest.validate()?;
        let materialized = materialize_manifest_hashes(manifest)?;
        let now = format_utc_nanos(Utc::now());
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        upsert_manifest_tx(&tx, &materialized, &now)?;
        tx.commit()?;
        Ok(())
    }

    pub fn get_manifest(&self, artifact_id: &str) -> Result<Option<Manifest>> {
        let json: Option<String> = self
            .conn
            .query_row(
                "SELECT manifest_json FROM artifacts WHERE artifact_id = ?1",
                params![artifact_id],
                |row| row.get(0),
            )
            .optional()?;
        match json {
            Some(raw) => Ok(Some(serde_json::from_str(&raw)?)),
            None => Ok(None),
        }
    }

    pub fn list_artifact_ids(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT artifact_id FROM artifacts ORDER BY produced_at DESC, artifact_id ASC",
        )?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn list_manifests(&self) -> Result<Vec<Manifest>> {
        let mut stmt = self.conn.prepare(
            "SELECT manifest_json FROM artifacts ORDER BY produced_at DESC, artifact_id ASC",
        )?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut manifests = Vec::with_capacity(rows.len());
        for raw in rows {
            manifests.push(serde_json::from_str::<Manifest>(&raw)?);
        }
        Ok(manifests)
    }

    pub fn find_manifests_by_ttid(&self, ttid: i64) -> Result<Vec<Manifest>> {
        let mut stmt = self.conn.prepare(
            "SELECT manifest_json FROM artifacts WHERE ttid = ?1 ORDER BY produced_at DESC, artifact_id ASC",
        )?;
        let rows = stmt
            .query_map(params![ttid], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut manifests = Vec::with_capacity(rows.len());
        for raw in rows {
            manifests.push(serde_json::from_str::<Manifest>(&raw)?);
        }
        Ok(manifests)
    }

    pub fn list_playback(&self) -> Result<HashMap<String, PlaybackState>> {
        let mut stmt = self.conn.prepare(
            "SELECT artifact_id, position_seconds, duration_seconds, completed, last_played_at FROM playback",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok(PlaybackState {
                    artifact_id: row.get(0)?,
                    position_seconds: row.get(1)?,
                    duration_seconds: row.get(2)?,
                    completed: row.get::<_, i64>(3)? != 0,
                    last_played_at: row.get(4)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut out = HashMap::with_capacity(rows.len());
        for state in rows {
            out.insert(state.artifact_id.clone(), state);
        }
        Ok(out)
    }

    pub fn list_artifacts(&self) -> Result<Vec<ArtifactRecord>> {
        self.artifact_records(None)
    }

    pub fn get_artifact(&self, artifact_id: &str) -> Result<Option<ArtifactRecord>> {
        Ok(self.artifact_records(Some(artifact_id))?.pop())
    }

    fn artifact_records(&self, id: Option<&str>) -> Result<Vec<ArtifactRecord>> {
        let mut artifacts = self.conn.prepare(if id.is_some() {
            "SELECT artifact_id, manifest_json FROM artifacts WHERE artifact_id = ?1"
        } else {
            "SELECT artifact_id, manifest_json FROM artifacts ORDER BY produced_at DESC, artifact_id ASC"
        })?;
        let mut paths = self.conn.prepare(
            "SELECT path, role, view, container, bytes, sha256, present, last_verified_at
             FROM artifact_files WHERE artifact_id = ?1 ORDER BY path ASC",
        )?;
        let mut records = Vec::new();
        let mut rows = artifacts.query(rusqlite::params_from_iter(id))?;
        while let Some(row) = rows.next()? {
            let artifact_id: String = row.get(0)?;
            let manifest: Manifest = serde_json::from_str(&row.get::<_, String>(1)?)?;
            if manifest.schema_version != SCHEMA_VERSION_V1
                || manifest.artifact_id != artifact_id
                || manifest.identity()?.artifact_id()? != artifact_id
            {
                return Err(Error::InvalidConfig(
                    "inconsistent stored manifest identity".into(),
                ));
            }

            let mut files = Vec::new();
            let mut file_rows = paths.query([&artifact_id])?;
            while let Some(file) = file_rows.next()? {
                files.push(ArtifactFile {
                    file: ManifestFile {
                        path: file.get(0)?,
                        role: file.get(1)?,
                        view: file.get(2)?,
                        container: file.get(3)?,
                        bytes: file.get(4)?,
                        sha256: file.get(5)?,
                    },
                    present: file.get(6)?,
                    last_verified_at: file
                        .get::<_, Option<String>>(7)?
                        .as_deref()
                        .map(parse_utc)
                        .transpose()?,
                });
            }
            records.push(ArtifactRecord { manifest, files });
        }
        Ok(records)
    }

    /// Non-destructively verifies all materialized files for `artifact_id`, optionally
    /// checking container magic bytes and streaming SHA-256 (backfilling empty hashes).
    pub fn verify(&mut self, artifact_id: &str, opts: VerifyOptions) -> Result<Verification> {
        let manifest = self
            .get_manifest(artifact_id)?
            .ok_or_else(|| Error::InvalidSelection(format!("artifact not found: {artifact_id}")))?;

        let mut persisted_rows: HashMap<String, (String, i64, String)> = HashMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT path, container, bytes, sha256 FROM artifact_files
                 WHERE artifact_id = ?1 ORDER BY path ASC",
            )?;
            let rows = stmt.query_map(params![artifact_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?;
            for row in rows {
                let (path, container, bytes, sha256) = row?;
                persisted_rows.insert(path, (container, bytes, sha256));
            }
        }

        let targets: Vec<StoredFileRow> = if opts.latest_materialization {
            manifest
                .files
                .iter()
                .map(|f| {
                    let persisted = persisted_rows.get(&f.path);
                    StoredFileRow {
                        path: f.path.clone(),
                        container: f.container.clone(),
                        bytes: f.bytes,
                        sha256: persisted
                            .map(|(_, _, sha)| sha.clone())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| f.sha256.clone()),
                        persisted: persisted.is_some(),
                    }
                })
                .collect()
        } else {
            let mut list: Vec<StoredFileRow> = persisted_rows
                .into_iter()
                .map(|(path, (container, bytes, sha256))| StoredFileRow {
                    path,
                    container,
                    bytes,
                    sha256,
                    persisted: true,
                })
                .collect();
            list.sort_by(|a, b| a.path.cmp(&b.path));
            list
        };

        let checked_at = Utc::now();
        let checked_at_str = format_utc_nanos(checked_at);

        let mut results = Vec::with_capacity(targets.len());
        let mut updates: Vec<(String, i64, String)> = Vec::new();
        let mut all_ok = !targets.is_empty();

        for target in &targets {
            let fv = verify_single_file(target, opts);
            let present_flag = if fv.status == FileStatus::Present {
                1
            } else {
                all_ok = false;
                0
            };
            if target.persisted {
                updates.push((target.path.clone(), present_flag, fv.sha256.clone()));
            }
            results.push(fv);
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (path, present, sha256) in updates {
            let affected = tx.execute(
                "UPDATE artifact_files
                 SET present = ?1,
                     sha256 = CASE WHEN ?1 = 1 AND sha256 = '' AND ?2 <> '' THEN ?2 ELSE sha256 END,
                     last_verified_at = ?3,
                     updated_at = ?3
                 WHERE artifact_id = ?4 AND path = ?5",
                params![present, sha256, checked_at_str, artifact_id, path],
            )?;
            if affected != 1 {
                return Err(Error::InvalidConfig(format!(
                    "expected 1 artifact_files row for ({artifact_id}, {path}), updated {affected}"
                )));
            }
        }
        tx.commit()?;

        Ok(Verification {
            artifact_id: artifact_id.to_string(),
            ok: all_ok,
            checked_at,
            files: results,
        })
    }

    pub fn verify_all(&mut self, opts: VerifyOptions) -> Result<Vec<Verification>> {
        let ids = self.list_artifact_ids()?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            out.push(self.verify(&id, opts)?);
        }
        Ok(out)
    }

    /// Coalesces one playback checkpoint. Older checkpoints are accepted as no-ops so
    /// concurrent writers cannot regress resume state. As in Go's `RecordPlayback`,
    /// allow at most five minutes of clock skew; repair older poisoned rows on write.
    pub fn upsert_playback(&mut self, state: &PlaybackState) -> Result<()> {
        let artifact_id = state.artifact_id.trim();
        if artifact_id.is_empty() {
            return Err(Error::InvalidSelection(
                "playback artifact ID is required".into(),
            ));
        }
        let pos = state.position_seconds;
        let duration = state.duration_seconds;
        if !pos.is_finite()
            || !duration.is_finite()
            || pos < 0.0
            || duration < 0.0
            || (duration > 0.0 && pos > duration)
        {
            return Err(Error::InvalidSelection(
                "invalid playback position or duration".into(),
            ));
        }
        let now = Utc::now();
        let latest = now + chrono::Duration::minutes(5);
        let played = parse_utc(state.last_played_at.trim())?;
        let last_played_at = format_utc_nanos(played);
        if played > latest || last_played_at == "0001-01-01T00:00:00.000000000Z" {
            return Err(Error::InvalidSelection(
                "invalid playback checkpoint time".into(),
            ));
        }
        let now = format_utc_nanos(now);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO playback (artifact_id, position_seconds, duration_seconds, completed, last_played_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(artifact_id) DO UPDATE SET
               position_seconds = CASE
                 WHEN excluded.last_played_at = playback.last_played_at
                 THEN max(playback.position_seconds, excluded.position_seconds)
                 ELSE excluded.position_seconds
               END,
               duration_seconds = CASE
                 WHEN excluded.last_played_at = playback.last_played_at
                 THEN CASE
                   WHEN max(playback.duration_seconds, excluded.duration_seconds) = 0
                     OR max(playback.position_seconds, excluded.position_seconds)
                       <= max(playback.duration_seconds, excluded.duration_seconds)
                   THEN max(playback.duration_seconds, excluded.duration_seconds)
                   ELSE 0
                 END
                 ELSE excluded.duration_seconds
               END,
               completed = CASE WHEN playback.completed = 1 OR excluded.completed = 1 THEN 1 ELSE 0 END,
               last_played_at = excluded.last_played_at,
               updated_at = excluded.updated_at
             WHERE excluded.last_played_at >= playback.last_played_at OR playback.last_played_at > ?7",
            params![
                artifact_id,
                pos,
                duration,
                if state.completed { 1 } else { 0 },
                last_played_at,
                now,
                format_utc_nanos(latest),
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn get_playback(&self, artifact_id: &str) -> Result<Option<PlaybackState>> {
        self.conn
            .query_row(
                "SELECT artifact_id, position_seconds, duration_seconds, completed, last_played_at
                 FROM playback WHERE artifact_id = ?1",
                params![artifact_id],
                |row| {
                    Ok(PlaybackState {
                        artifact_id: row.get(0)?,
                        position_seconds: row.get(1)?,
                        duration_seconds: row.get(2)?,
                        completed: row.get::<_, i64>(3)? != 0,
                        last_played_at: row.get(4)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    /// Creates a durable `pending` job with UUIDv4 validation and normalized expected artifact.
    pub fn create_job(
        &mut self,
        job_id: &str,
        kind: JobKind,
        expected: ExpectedArtifact,
    ) -> Result<()> {
        let parsed = Uuid::parse_str(job_id)
            .map_err(|_| Error::InvalidSelection(format!("job_id must be a UUIDv4: {job_id:?}")))?;
        if parsed.get_version() != Some(Version::Random) {
            return Err(Error::InvalidSelection(format!(
                "job_id must be a UUIDv4: {job_id:?}"
            )));
        }
        let (norm_expected, logical_artifact_id) = expected.normalize()?;
        let expected_json = serde_json::to_string(&norm_expected)?;
        let now = format_utc_nanos(Utc::now());

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO jobs (
                job_id, kind, status, logical_artifact_id, completed_artifact_id,
                expected_artifact_json, attempts, error_summary, created_at,
                started_at, finished_at, updated_at
             ) VALUES (?1, ?2, 'pending', ?3, NULL, ?4, 0, '', ?5, NULL, NULL, ?5)",
            params![
                job_id,
                kind.as_str(),
                logical_artifact_id,
                expected_json,
                now
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Transitions a `pending` or `recoverable` job to `running` and increments `attempts`.
    pub fn start_job(&mut self, job_id: &str) -> Result<()> {
        let now = format_utc_nanos(Utc::now());
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let affected = tx.execute(
            "UPDATE jobs
             SET status = 'running',
                 attempts = attempts + 1,
                 started_at = ?1,
                 finished_at = NULL,
                 error_summary = '',
                 updated_at = ?1
             WHERE job_id = ?2 AND status IN ('pending', 'recoverable')",
            params![now, job_id],
        )?;
        if affected == 0 {
            let status = fetch_job_status_tx(&tx, job_id)?;
            return Err(classify_transition_error(job_id, status, "start"));
        }
        tx.commit()?;
        Ok(())
    }

    /// Atomically persists the completed manifest and marks the job `completed`.
    /// Idempotent if already completed with the exact same `artifact_id`.
    pub fn complete_job_with_manifest(&mut self, job_id: &str, manifest: &Manifest) -> Result<()> {
        manifest.validate()?;

        // Verify pins as well as missing digests before opening the write txn.
        let materialized = materialize_manifest_hashes(manifest).map_err(|e| match e {
            Error::FileUnstable(message) => Error::JobOutputUnstable(message),
            other => other,
        })?;

        let now = format_utc_nanos(Utc::now());
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row: Option<(String, String, Option<String>, String)> = tx
            .query_row(
                "SELECT status, logical_artifact_id, completed_artifact_id, expected_artifact_json
                 FROM jobs WHERE job_id = ?1",
                params![job_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((status_raw, logical_id, completed_id, expected_json)) = row else {
            return Err(Error::JobNotFound(job_id.to_string()));
        };
        let status = JobStatus::parse(&status_raw)?;
        let expected: ExpectedArtifact = serde_json::from_str(&expected_json)?;

        if logical_id != materialized.artifact_id || !expected.matches_manifest(&materialized) {
            return Err(Error::InvalidSelection(format!(
                "manifest {} does not match job {job_id} expectation",
                materialized.artifact_id
            )));
        }

        if status == JobStatus::Completed
            && completed_id.as_deref() == Some(materialized.artifact_id.as_str())
        {
            tx.commit()?;
            return Ok(());
        }
        if !matches!(status, JobStatus::Running | JobStatus::Recoverable) {
            return Err(classify_transition_error(job_id, Some(status), "complete"));
        }

        upsert_manifest_tx(&tx, &materialized, &now)?;
        tx.execute(
            "UPDATE jobs
             SET status = 'completed',
                 completed_artifact_id = ?1,
                 error_summary = '',
                 finished_at = ?2,
                 updated_at = ?2
             WHERE job_id = ?3",
            params![materialized.artifact_id, now, job_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn fail_job(&mut self, job_id: &str, summary: &str) -> Result<()> {
        let scrubbed = truncate_chars(&scrub_text(summary.trim()), MAX_ERROR_SUMMARY_CHARS);
        let now = format_utc_nanos(Utc::now());
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let affected = tx.execute(
            "UPDATE jobs
             SET status = 'failed',
                 error_summary = ?1,
                 finished_at = ?2,
                 updated_at = ?2
             WHERE job_id = ?3 AND status IN ('pending', 'running', 'recoverable')",
            params![scrubbed, now, job_id],
        )?;
        if affected == 0 {
            let status = fetch_job_status_tx(&tx, job_id)?;
            return Err(classify_transition_error(job_id, status, "fail"));
        }
        tx.commit()?;
        Ok(())
    }

    pub fn cancel_job(&mut self, job_id: &str) -> Result<()> {
        let now = format_utc_nanos(Utc::now());
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let affected = tx.execute(
            "UPDATE jobs
             SET status = 'canceled',
                 finished_at = ?1,
                 updated_at = ?1
             WHERE job_id = ?2 AND status IN ('pending', 'running', 'recoverable')",
            params![now, job_id],
        )?;
        if affected == 0 {
            let status = fetch_job_status_tx(&tx, job_id)?;
            return Err(classify_transition_error(job_id, status, "cancel"));
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_job(&self, job_id: &str) -> Result<Job> {
        let row = self
            .conn
            .query_row(
                "SELECT job_id, kind, status, logical_artifact_id, completed_artifact_id,
                        expected_artifact_json, attempts, error_summary, created_at,
                        started_at, finished_at, updated_at
                 FROM jobs WHERE job_id = ?1",
                params![job_id],
                row_to_raw_job,
            )
            .optional()?;
        match row {
            Some(raw) => raw.into_job(),
            None => Err(Error::JobNotFound(job_id.to_string())),
        }
    }

    pub fn list_jobs(&self) -> Result<Vec<Job>> {
        let mut stmt = self.conn.prepare(
            "SELECT job_id, kind, status, logical_artifact_id, completed_artifact_id,
                    expected_artifact_json, attempts, error_summary, created_at,
                    started_at, finished_at, updated_at
             FROM jobs ORDER BY created_at DESC, job_id ASC",
        )?;
        let rows = stmt
            .query_map([], row_to_raw_job)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows.into_iter().map(RawJobRow::into_job).collect()
    }

    pub fn list_recoverable_jobs(&self, kind: Option<JobKind>) -> Result<Vec<Job>> {
        let raw_rows = match kind {
            Some(k) => {
                let mut stmt = self.conn.prepare(
                    "SELECT job_id, kind, status, logical_artifact_id, completed_artifact_id,
                            expected_artifact_json, attempts, error_summary, created_at,
                            started_at, finished_at, updated_at
                     FROM jobs
                     WHERE status = 'recoverable' AND kind = ?1
                     ORDER BY created_at ASC, job_id ASC",
                )?;
                stmt.query_map(params![k.as_str()], row_to_raw_job)?
                    .collect::<std::result::Result<Vec<_>, _>>()?
            }
            None => {
                let mut stmt = self.conn.prepare(
                    "SELECT job_id, kind, status, logical_artifact_id, completed_artifact_id,
                            expected_artifact_json, attempts, error_summary, created_at,
                            started_at, finished_at, updated_at
                     FROM jobs
                     WHERE status = 'recoverable'
                     ORDER BY created_at ASC, job_id ASC",
                )?;
                stmt.query_map([], row_to_raw_job)?
                    .collect::<std::result::Result<Vec<_>, _>>()?
            }
        };
        raw_rows.into_iter().map(RawJobRow::into_job).collect()
    }

    /// Marks orphaned `running` work of one producer kind `recoverable` on startup.
    /// Jobs owned by other producer kinds are never claimed.
    pub fn mark_running_jobs_recoverable(&mut self, kind: JobKind) -> Result<usize> {
        let now = format_utc_nanos(Utc::now());
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let count = tx.execute(
            "UPDATE jobs
             SET status = 'recoverable',
                 error_summary = 'interrupted before durable completion',
                 updated_at = ?1
             WHERE status = 'running' AND kind = ?2",
            params![now, kind.as_str()],
        )?;
        tx.commit()?;
        Ok(count)
    }

    /// Recovery output separating complete output sets from jobs that still need
    /// a future retry. Matches `library.RecoveryResult`.
    pub fn recover_interrupted_jobs(&mut self, kind: JobKind) -> Result<WatchRecovery> {
        self.mark_running_jobs_recoverable(kind)?;
        let mut result = WatchRecovery::default();
        for job in self.list_recoverable_jobs(Some(kind))? {
            let manifest = match job.expected.build_manifest() {
                Ok(manifest) => manifest,
                Err(_) => {
                    self.set_recoverable_summary(&job.id, "expected outputs are not yet valid")?;
                    result.pending.push(job.id);
                    continue;
                }
            };
            match self.complete_job_with_manifest(&job.id, &manifest) {
                Ok(()) => {
                    result.recovered.push(job.id.clone());
                    result.artifacts.push(RecoveredArtifact {
                        job_id: job.id,
                        manifest,
                    });
                }
                Err(Error::JobTerminal(_) | Error::JobTransition(_) | Error::JobNotFound(_)) => {
                    result.skipped.push(job.id);
                }
                Err(Error::JobOutputUnstable(_)) => {
                    self.set_recoverable_summary(
                        &job.id,
                        "completed outputs changed or became unreadable before recording",
                    )?;
                    result.pending.push(job.id);
                }
                Err(e) => return Err(e),
            }
        }
        Ok(result)
    }

    fn set_recoverable_summary(&mut self, job_id: &str, summary: &str) -> Result<()> {
        let scrubbed = truncate_chars(&scrub_text(summary.trim()), MAX_ERROR_SUMMARY_CHARS);
        let now = format_utc_nanos(Utc::now());
        self.conn.execute(
            "UPDATE jobs SET error_summary = ?1, updated_at = ?2
             WHERE job_id = ?3 AND status = 'recoverable'",
            params![scrubbed, now, job_id],
        )?;
        Ok(())
    }

    /// Claims the durable watch job for `expected`'s logical artifact. A matching
    /// pending/recoverable job is reused (preserving its produced time and attempt
    /// count) and superseded plans are failed before a replacement is created.
    pub fn claim_watch_job(&mut self, expected: ExpectedArtifact) -> Result<ClaimedWatchJob> {
        let (expected, logical_artifact_id) = expected.normalize()?;
        let mut chosen: Option<Job> = None;
        for job in self.list_open_watch_jobs(&logical_artifact_id)? {
            if chosen.is_none() && same_output_plan(&job.expected, &expected) {
                chosen = Some(job);
                continue;
            }
            self.fail_job(
                &job.id,
                "recoverable watch job was superseded by a new output plan",
            )?;
        }

        let (job_id, expected, reused) = match chosen {
            Some(job) => (job.id, job.expected, true),
            None => {
                let id = Uuid::new_v4().to_string();
                self.create_job(&id, JobKind::Watch, expected.clone())?;
                (id, expected, false)
            }
        };
        self.start_job(&job_id)?;
        Ok(ClaimedWatchJob {
            job_id,
            expected,
            reused,
        })
    }

    fn list_open_watch_jobs(&self, logical_artifact_id: &str) -> Result<Vec<Job>> {
        let mut stmt = self.conn.prepare(
            "SELECT job_id, kind, status, logical_artifact_id, completed_artifact_id,
                    expected_artifact_json, attempts, error_summary, created_at,
                    started_at, finished_at, updated_at
             FROM jobs
             WHERE kind = 'watch' AND logical_artifact_id = ?1
               AND status IN ('pending', 'recoverable')
             ORDER BY created_at ASC, job_id ASC",
        )?;
        let rows = stmt
            .query_map(params![logical_artifact_id], row_to_raw_job)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows.into_iter().map(RawJobRow::into_job).collect()
    }

    /// Counts failed watch jobs per logical artifact so a cycle can retry lectures
    /// that have never permanently failed before ones that already have.
    pub fn watch_failure_ranks(&self) -> Result<HashMap<String, i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT logical_artifact_id, COUNT(*)
             FROM jobs WHERE kind = 'watch' AND status = 'failed'
             GROUP BY logical_artifact_id",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows.into_iter().collect())
    }
}

/// Creates a private state directory without changing permissions on existing paths.
pub(crate) fn prepare_private_state_dir(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            builder.create(path)?;
            fs::symlink_metadata(path)?
        }
        Err(err) => return Err(err.into()),
    };
    if !meta.is_dir() {
        return Err(Error::InvalidConfig(
            "library state path must end in a real directory".into(),
        ));
    }
    #[cfg(unix)]
    check_private_mode(&meta, 0o700, "library state directory")?;
    Ok(())
}

#[cfg(unix)]
fn check_private_mode(meta: &fs::Metadata, mode: u32, label: &str) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    if meta.mode() & 0o777 != mode {
        return Err(Error::InvalidConfig(format!(
            "{label} must have mode {mode:04o}"
        )));
    }
    // SAFETY: `geteuid` has no preconditions.
    if meta.uid() != unsafe { libc::geteuid() } {
        return Err(Error::InvalidConfig(format!(
            "{label} must be owned by the current user"
        )));
    }
    Ok(())
}

/// Recovered output set from one interrupted watch job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveredArtifact {
    pub job_id: String,
    pub manifest: Manifest,
}

/// Result of startup recovery: complete outputs, jobs still waiting for a retry,
/// and jobs skipped because another actor already resolved their state.
#[derive(Debug, Clone, Default)]
pub struct WatchRecovery {
    pub recovered: Vec<String>,
    pub pending: Vec<String>,
    pub skipped: Vec<String>,
    pub artifacts: Vec<RecoveredArtifact>,
}

/// Durable watch job leased for one download attempt.
#[derive(Debug, Clone)]
pub struct ClaimedWatchJob {
    pub job_id: String,
    pub expected: ExpectedArtifact,
    pub reused: bool,
}

fn same_output_plan(left: &ExpectedArtifact, right: &ExpectedArtifact) -> bool {
    if left.lecture != right.lecture
        || left.producer != right.producer
        || left.selection != right.selection
        || left.files.len() != right.files.len()
    {
        return false;
    }
    left.files.iter().zip(&right.files).all(|(l, r)| {
        l.path == r.path && l.role == r.role && l.view == r.view && l.container == r.container
    })
}

struct RawJobRow {
    id: String,
    kind: String,
    status: String,
    logical_artifact_id: String,
    completed_artifact_id: Option<String>,
    expected_artifact_json: String,
    attempts: i64,
    error_summary: String,
    created_at: String,
    started_at: Option<String>,
    finished_at: Option<String>,
    updated_at: String,
}

impl RawJobRow {
    fn into_job(self) -> Result<Job> {
        Ok(Job {
            id: self.id,
            kind: JobKind::parse(&self.kind)?,
            status: JobStatus::parse(&self.status)?,
            logical_artifact_id: self.logical_artifact_id,
            completed_artifact_id: self.completed_artifact_id.unwrap_or_default(),
            expected: serde_json::from_str(&self.expected_artifact_json)?,
            attempts: self.attempts,
            error_summary: self.error_summary,
            created_at: parse_utc(&self.created_at)?,
            started_at: self.started_at.as_deref().map(parse_utc).transpose()?,
            finished_at: self.finished_at.as_deref().map(parse_utc).transpose()?,
            updated_at: parse_utc(&self.updated_at)?,
        })
    }
}

fn row_to_raw_job(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawJobRow> {
    Ok(RawJobRow {
        id: row.get(0)?,
        kind: row.get(1)?,
        status: row.get(2)?,
        logical_artifact_id: row.get(3)?,
        completed_artifact_id: row.get(4)?,
        expected_artifact_json: row.get(5)?,
        attempts: row.get(6)?,
        error_summary: row.get(7)?,
        created_at: row.get(8)?,
        started_at: row.get(9)?,
        finished_at: row.get(10)?,
        updated_at: row.get(11)?,
    })
}

/// Canonicalize external selections just like Manifest::build, then verify
/// every current file on a stable, non-symlink descriptor.
fn materialize_manifest_hashes(manifest: &Manifest) -> Result<Manifest> {
    let mut materialized = manifest.clone();
    let id = manifest.identity()?;
    materialized.selection.views = id.views.to_string();
    materialized.selection.quality = id.quality.to_string();
    materialized.selection.audio_format =
        id.audio_format.map(|f| f.to_string()).unwrap_or_default();
    for f in &mut materialized.files {
        f.view = f.view.parse::<View>()?.to_string();
        f.container = normalize_container(&f.container);
        let (bytes, sha) = hash_regular_file(Path::new(&f.path))
            .map_err(|e| Error::FileUnstable(format!("failed to hash {}: {e}", f.path)))?;
        if bytes != f.bytes {
            return Err(Error::FileUnstable(format!(
                "size drift on {}: expected {}, got {bytes}",
                f.path, f.bytes
            )));
        }
        if !f.sha256.is_empty() && f.sha256 != sha {
            return Err(Error::FileUnstable(format!(
                "digest mismatch on {}",
                f.path
            )));
        }
        f.sha256 = sha;
    }
    Ok(materialized)
}

fn fetch_job_status_tx(tx: &rusqlite::Transaction<'_>, job_id: &str) -> Result<Option<JobStatus>> {
    let raw: Option<String> = tx
        .query_row(
            "SELECT status FROM jobs WHERE job_id = ?1",
            params![job_id],
            |r| r.get(0),
        )
        .optional()?;
    raw.as_deref().map(JobStatus::parse).transpose()
}

fn classify_transition_error(job_id: &str, status: Option<JobStatus>, action: &str) -> Error {
    match status {
        None => Error::JobNotFound(job_id.to_string()),
        Some(s) if s.is_terminal() => Error::JobTerminal(format!(
            "cannot {action} job {job_id} in terminal state {}",
            s.as_str()
        )),
        Some(s) => Error::JobTransition(format!(
            "cannot {action} job {job_id} from state {}",
            s.as_str()
        )),
    }
}

fn upsert_manifest_tx(
    tx: &rusqlite::Transaction<'_>,
    manifest: &Manifest,
    now: &str,
) -> Result<()> {
    let produced_at = format_utc_nanos(manifest.produced_at);
    let manifest_json = serde_json::to_string(manifest)?;

    let affected = tx.execute(
        "INSERT INTO artifacts (
            artifact_id, schema_version, institute_id, subject_id, session_id, ttid,
            views, quality, audio_only, audio_format, manifest_json, produced_at,
            created_at, updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
        ON CONFLICT(artifact_id) DO UPDATE SET
            views = excluded.views,
            quality = excluded.quality,
            audio_only = excluded.audio_only,
            audio_format = excluded.audio_format,
            manifest_json = excluded.manifest_json,
            produced_at = excluded.produced_at,
            updated_at = excluded.updated_at
        WHERE artifacts.institute_id = excluded.institute_id
          AND artifacts.subject_id = excluded.subject_id
          AND artifacts.session_id = excluded.session_id
          AND artifacts.ttid = excluded.ttid",
        params![
            manifest.artifact_id,
            manifest.schema_version,
            manifest.lecture.institute_id,
            manifest.lecture.subject_id,
            manifest.lecture.session_id,
            manifest.lecture.ttid,
            manifest.selection.views,
            manifest.selection.quality,
            if manifest.selection.audio_only { 1 } else { 0 },
            manifest.selection.audio_format,
            manifest_json,
            produced_at,
            now,
            now,
        ],
    )?;
    if affected != 1 {
        return Err(Error::InvalidSelection(format!(
            "artifact_id {} collides with different immutable identity",
            manifest.artifact_id
        )));
    }

    for file in &manifest.files {
        tx.execute(
            "INSERT INTO artifact_files (
                artifact_id, path, role, view, container, bytes, sha256, present,
                last_verified_at, created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, ?9, ?10)
            ON CONFLICT(artifact_id, path) DO UPDATE SET
                role = excluded.role,
                view = excluded.view,
                container = excluded.container,
                bytes = excluded.bytes,
                sha256 = excluded.sha256,
                present = 1,
                last_verified_at = excluded.last_verified_at,
                updated_at = excluded.updated_at",
            params![
                manifest.artifact_id,
                file.path,
                file.role,
                file.view,
                file.container,
                file.bytes,
                file.sha256,
                now,
                now,
                now,
            ],
        )?;
    }
    Ok(())
}

fn verify_single_file(row: &StoredFileRow, opts: VerifyOptions) -> FileVerification {
    let path = Path::new(&row.path);
    let mut fv = FileVerification {
        path: row.path.clone(),
        status: FileStatus::Present,
        expected_bytes: row.bytes,
        actual_bytes: 0,
        sha256: row.sha256.clone(),
        error: String::new(),
    };

    let lstat = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fv.status = FileStatus::Missing;
            fv.error = "file not found".into();
            return fv;
        }
        Err(e) => {
            fv.status = FileStatus::Unreadable;
            fv.error = e.to_string();
            return fv;
        }
    };
    if lstat.file_type().is_symlink() || !lstat.is_file() {
        fv.status = FileStatus::NotRegular;
        fv.error = "path is not a regular file".into();
        return fv;
    }

    let (mut file, meta) = match open_completed_file(path) {
        Ok(pair) => pair,
        Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            fv.status = FileStatus::Missing;
            fv.error = "file disappeared".into();
            return fv;
        }
        Err(Error::FileUnstable(msg)) | Err(Error::InvalidSelection(msg)) => {
            fv.status = FileStatus::NotRegular;
            fv.error = msg;
            return fv;
        }
        Err(e) => {
            fv.status = FileStatus::Unreadable;
            fv.error = e.to_string();
            return fv;
        }
    };

    fv.actual_bytes = meta.len() as i64;
    if fv.actual_bytes != row.bytes {
        fv.status = FileStatus::SizeMismatch;
        fv.error = format!("expected {} bytes, found {}", row.bytes, fv.actual_bytes);
        return fv;
    }

    if opts.container
        && let Err(e) = verify_container_signature(&mut file, path, &row.container)
    {
        fv.status = match e {
            Error::ContainerMismatch { .. } => FileStatus::ContainerMismatch,
            _ => FileStatus::Unreadable,
        };
        fv.error = e.to_string();
        return fv;
    }

    if opts.hash {
        match stream_sha256(&mut file) {
            Ok((bytes_read, actual_sha)) => {
                if bytes_read != row.bytes {
                    fv.status = FileStatus::SizeMismatch;
                    fv.actual_bytes = bytes_read;
                    fv.error = "file size changed while hashing".into();
                    return fv;
                }
                if !row.sha256.is_empty() && actual_sha != row.sha256 {
                    fv.status = FileStatus::HashMismatch;
                    fv.sha256 = actual_sha;
                    fv.error = "sha256 digest mismatch".into();
                    return fv;
                }
                fv.sha256 = actual_sha;
            }
            Err(e) => {
                fv.status = FileStatus::Unreadable;
                fv.error = e.to_string();
                return fv;
            }
        }
    }

    if let Err(e) = validate_stable_file(path, &file, &meta) {
        fv.status = FileStatus::NotRegular;
        fv.error = e.to_string();
        return fv;
    }

    fv
}

/// Thread-safe async handle for `Library` so a Rune GUI or async CLI never blocks
/// the UI/executor thread on SQLite writes or `fsync`.
#[derive(Clone)]
pub struct LibraryHandle {
    inner: Arc<Mutex<Library>>,
}

impl LibraryHandle {
    pub fn open(path: PathBuf) -> Result<Self> {
        Ok(Self {
            inner: Arc::new(Mutex::new(Library::open(&path)?)),
        })
    }

    async fn with_lib<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Library) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = inner
                .lock()
                .map_err(|_| Error::InvalidConfig("library mutex poisoned".into()))?;
            f(&mut guard)
        })
        .await
        .map_err(|e| Error::InvalidConfig(e.to_string()))?
    }

    pub async fn record_manifest(&self, manifest: Manifest) -> Result<()> {
        self.with_lib(move |lib| lib.record_manifest(&manifest))
            .await
    }

    pub async fn get_manifest(&self, artifact_id: String) -> Result<Option<Manifest>> {
        self.with_lib(move |lib| lib.get_manifest(&artifact_id))
            .await
    }

    pub async fn list_artifact_ids(&self) -> Result<Vec<String>> {
        self.with_lib(|lib| lib.list_artifact_ids()).await
    }

    pub async fn list_manifests(&self) -> Result<Vec<Manifest>> {
        self.with_lib(|lib| lib.list_manifests()).await
    }

    pub async fn find_manifests_by_ttid(&self, ttid: i64) -> Result<Vec<Manifest>> {
        self.with_lib(move |lib| lib.find_manifests_by_ttid(ttid))
            .await
    }

    pub async fn upsert_playback(&self, state: PlaybackState) -> Result<()> {
        self.with_lib(move |lib| lib.upsert_playback(&state)).await
    }

    pub async fn get_playback(&self, artifact_id: String) -> Result<Option<PlaybackState>> {
        self.with_lib(move |lib| lib.get_playback(&artifact_id))
            .await
    }

    pub async fn list_playback(&self) -> Result<HashMap<String, PlaybackState>> {
        self.with_lib(|lib| lib.list_playback()).await
    }

    pub async fn verify(&self, artifact_id: String, opts: VerifyOptions) -> Result<Verification> {
        self.with_lib(move |lib| lib.verify(&artifact_id, opts))
            .await
    }

    pub async fn verify_all(&self, opts: VerifyOptions) -> Result<Vec<Verification>> {
        self.with_lib(move |lib| lib.verify_all(opts)).await
    }

    pub async fn check(&self) -> Result<()> {
        self.with_lib(|lib| lib.check()).await
    }

    pub async fn create_job(
        &self,
        job_id: String,
        kind: JobKind,
        expected: ExpectedArtifact,
    ) -> Result<()> {
        self.with_lib(move |lib| lib.create_job(&job_id, kind, expected))
            .await
    }

    pub async fn start_job(&self, job_id: String) -> Result<()> {
        self.with_lib(move |lib| lib.start_job(&job_id)).await
    }

    pub async fn complete_job_with_manifest(
        &self,
        job_id: String,
        manifest: Manifest,
    ) -> Result<()> {
        self.with_lib(move |lib| lib.complete_job_with_manifest(&job_id, &manifest))
            .await
    }

    pub async fn list_recoverable_jobs(&self, kind: Option<JobKind>) -> Result<Vec<Job>> {
        self.with_lib(move |lib| lib.list_recoverable_jobs(kind))
            .await
    }

    pub async fn fail_job(&self, job_id: String, summary: String) -> Result<()> {
        self.with_lib(move |lib| lib.fail_job(&job_id, &summary))
            .await
    }

    pub async fn cancel_job(&self, job_id: String) -> Result<()> {
        self.with_lib(move |lib| lib.cancel_job(&job_id)).await
    }

    pub async fn mark_running_jobs_recoverable(&self, kind: JobKind) -> Result<usize> {
        self.with_lib(move |lib| lib.mark_running_jobs_recoverable(kind))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifact::{
        BuildInput, FileSpec, Identity, ManifestFile, ManifestLecture, ManifestSelection, Producer,
        SCHEMA_VERSION_V1,
    };
    use crate::selection::{Quality, View};
    use crate::test_support::private_tempdir as tempdir;

    fn sample_lecture() -> ManifestLecture {
        ManifestLecture {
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
        }
    }

    #[cfg(not(unix))]
    #[test]
    fn unsupported_targets_do_not_create_library_state() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state/library.db");
        assert!(matches!(Library::open(&path), Err(Error::InvalidConfig(_))));
        assert!(!path.parent().unwrap().exists());
    }

    #[cfg(unix)]
    #[test]
    fn library_rejects_non_private_and_symlink_state_paths() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = tempdir().unwrap();
        let state = dir.path().join("state");
        let db = state.join("library.db");
        fs::create_dir(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(Library::open(&db).is_err());
        assert!(!db.exists());

        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        let link = dir.path().join("linked-state");
        symlink(&state, &link).unwrap();
        assert!(Library::open(&link.join("library.db")).is_err());
        assert!(!db.exists());

        drop(Library::open(&db).unwrap());
        fs::set_permissions(&db, fs::Permissions::from_mode(0o400)).unwrap();
        assert!(Library::open(&db).is_err());
    }

    #[test]
    fn opens_migrates_records_manifest_and_sticky_playback() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("library.db");
        let mut lib = Library::open(&db_path).unwrap();
        lib.check().unwrap();
        assert!(lib.list_artifact_ids().unwrap().is_empty());

        let id = Identity {
            institute_id: 1,
            subject_id: 10,
            session_id: 20,
            ttid: 999,
            audio_only: false,
            views: View::Left,
            quality: Quality::P720,
            audio_format: None,
        };
        let aid = id.artifact_id().unwrap();
        let path = dir.path().join("lecture_1.mp4");
        fs::write(&path, b"\x00\x00\x00\x18ftypisom").unwrap();
        let (bytes, sha256) = hash_regular_file(&path).unwrap();
        let manifest = Manifest {
            schema_version: SCHEMA_VERSION_V1,
            artifact_id: aid.clone(),
            lecture: sample_lecture(),
            selection: ManifestSelection {
                views: "left".into(),
                quality: "720".into(),
                audio_only: false,
                audio_format: String::new(),
            },
            files: vec![ManifestFile {
                path: path.to_string_lossy().into_owned(),
                role: "video".into(),
                view: "left".into(),
                container: "mp4".into(),
                bytes,
                sha256,
            }],
            produced_at: Utc::now(),
            producer: Producer {
                name: "impartus-core".into(),
                version: "0.1.0".into(),
            },
        };

        lib.record_manifest(&manifest).unwrap();
        assert_eq!(lib.list_artifact_ids().unwrap(), vec![aid.clone()]);
        assert_eq!(lib.get_manifest(&aid).unwrap().unwrap().artifact_id, aid);

        lib.upsert_playback(&PlaybackState {
            artifact_id: aid.clone(),
            position_seconds: 100.0,
            duration_seconds: 3600.0,
            completed: true,
            last_played_at: format_utc_nanos(Utc::now()),
        })
        .unwrap();
        lib.upsert_playback(&PlaybackState {
            artifact_id: aid.clone(),
            position_seconds: 50.0,
            duration_seconds: 3600.0,
            completed: false,
            last_played_at: format_utc_nanos(Utc::now()),
        })
        .unwrap();
        let pb = lib.get_playback(&aid).unwrap().unwrap();
        assert!(pb.completed, "completion must remain sticky");
    }

    #[test]
    fn verify_backfills_hash_and_detects_mutations_non_destructively() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("library.db");
        let mp4 = dir.path().join("lec.mp4");
        fs::write(&mp4, b"\x00\x00\x00\x18ftypisom12345678").unwrap();

        let manifest = Manifest::build(BuildInput {
            lecture: sample_lecture(),
            selection: ManifestSelection {
                views: "left".into(),
                quality: "720".into(),
                audio_only: false,
                audio_format: String::new(),
            },
            files: vec![FileSpec {
                path: mp4.clone(),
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
        .unwrap();

        let mut lib = Library::open(&db_path).unwrap();
        lib.record_manifest(&manifest).unwrap();
        // Simulate a legacy row written before record_manifest filled digests.
        lib.conn
            .execute(
                "UPDATE artifact_files SET sha256 = '' WHERE artifact_id = ?1",
                params![manifest.artifact_id],
            )
            .unwrap();

        // First verify with --hash + container backfills empty sha256.
        let v1 = lib
            .verify(
                &manifest.artifact_id,
                VerifyOptions {
                    hash: true,
                    container: true,
                    latest_materialization: false,
                },
            )
            .unwrap();
        assert!(v1.ok);
        assert_eq!(v1.files[0].status, FileStatus::Present);
        assert_eq!(v1.files[0].sha256.len(), 64);

        // Mutate bytes (same length, still ftyp) -> HashMismatch.
        fs::write(&mp4, b"\x00\x00\x00\x18ftypisom99999999").unwrap();
        let v2 = lib
            .verify(
                &manifest.artifact_id,
                VerifyOptions {
                    hash: true,
                    container: true,
                    latest_materialization: false,
                },
            )
            .unwrap();
        assert!(!v2.ok);
        assert_eq!(v2.files[0].status, FileStatus::HashMismatch);

        // Remove file -> Missing, but row still exists in library.
        fs::remove_file(&mp4).unwrap();
        let v3 = lib
            .verify(&manifest.artifact_id, VerifyOptions::default())
            .unwrap();
        assert!(!v3.ok);
        assert_eq!(v3.files[0].status, FileStatus::Missing);
        assert!(lib.get_manifest(&manifest.artifact_id).unwrap().is_some());
    }

    #[test]
    fn durable_job_lifecycle_and_recovery() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("library.db");
        let mp4 = dir.path().join("job_out.mp4");
        fs::write(&mp4, b"\x00\x00\x00\x18ftypisom_payload").unwrap();

        let produced_at = Utc::now();
        let expected = ExpectedArtifact {
            lecture: sample_lecture(),
            selection: ManifestSelection {
                views: "left".into(),
                quality: "720".into(),
                audio_only: false,
                audio_format: String::new(),
            },
            files: vec![ExpectedFile {
                path: mp4.to_string_lossy().into_owned(),
                role: "video".into(),
                view: "left".into(),
                container: "mp4".into(),
                sha256: String::new(),
            }],
            produced_at,
            producer: Producer {
                name: "impartus-core".into(),
                version: "0.1.0".into(),
            },
        };

        let mut lib = Library::open(&db_path).unwrap();
        let job_id = Uuid::new_v4().to_string();
        lib.create_job(&job_id, JobKind::Download, expected.clone())
            .unwrap();
        lib.start_job(&job_id).unwrap();
        assert_eq!(lib.get_job(&job_id).unwrap().attempts, 1);

        // Simulate crash recovery
        assert_eq!(
            lib.mark_running_jobs_recoverable(JobKind::Download)
                .unwrap(),
            1
        );
        let recoverable = lib.list_recoverable_jobs(Some(JobKind::Download)).unwrap();
        assert_eq!(recoverable.len(), 1);
        assert_eq!(recoverable[0].id, job_id);

        // Resume and complete atomically
        lib.start_job(&job_id).unwrap();
        assert_eq!(lib.get_job(&job_id).unwrap().attempts, 2);

        let manifest = Manifest::build(BuildInput {
            lecture: sample_lecture(),
            selection: expected.selection,
            files: vec![FileSpec {
                path: mp4,
                role: "video".into(),
                view: "left".into(),
                container: "mp4".into(),
                sha256: None,
                verify_container: true,
            }],
            produced_at,
            producer: expected.producer,
        })
        .unwrap();

        lib.complete_job_with_manifest(&job_id, &manifest).unwrap();
        // Idempotent second completion
        lib.complete_job_with_manifest(&job_id, &manifest).unwrap();

        let done = lib.get_job(&job_id).unwrap();
        assert_eq!(done.status, JobStatus::Completed);
        assert_eq!(done.completed_artifact_id, manifest.artifact_id);
        assert!(matches!(
            lib.fail_job(&job_id, "late"),
            Err(Error::JobTerminal(_))
        ));
    }

    #[test]
    fn rejects_newer_schema_version() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("future.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.pragma_update(None, "user_version", 99).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&db_path, fs::Permissions::from_mode(0o600)).unwrap();
            }
        }
        assert!(Library::open(&db_path).is_err());
    }

    fn video_expected(lecture: ManifestLecture, path: &Path) -> ExpectedArtifact {
        ExpectedArtifact {
            lecture,
            selection: ManifestSelection {
                views: "left".into(),
                quality: "720".into(),
                audio_only: false,
                audio_format: String::new(),
            },
            files: vec![ExpectedFile {
                path: path.to_string_lossy().into_owned(),
                role: "video".into(),
                view: "left".into(),
                container: "mp4".into(),
                sha256: String::new(),
            }],
            produced_at: Utc::now(),
            producer: Producer {
                name: "impartus-core".into(),
                version: "0.1.0".into(),
            },
        }
    }

    #[test]
    fn job_diagnostics_scrub_sensitive_text_before_persistence() {
        let dir = tempdir().unwrap();
        let mut lib = Library::open(&dir.path().join("library.db")).unwrap();
        let expected = video_expected(sample_lecture(), &dir.path().join("local.mp4"));
        let job = Uuid::new_v4().to_string();
        lib.create_job(&job, JobKind::Download, expected).unwrap();
        lib.start_job(&job).unwrap();
        lib.mark_running_jobs_recoverable(JobKind::Download)
            .unwrap();
        lib.set_recoverable_summary(&job, "Cookie: session=SYNTHETIC_MARKER")
            .unwrap();
        assert_eq!(lib.get_job(&job).unwrap().error_summary, "REDACTED");
        lib.fail_job(&job, "config: password = SYNTHETIC_MARKER")
            .unwrap();
        assert_eq!(lib.get_job(&job).unwrap().error_summary, "REDACTED");
    }

    #[test]
    fn pinned_files_must_still_exist_and_match_before_either_commit() {
        let dir = tempdir().unwrap();
        let mut lib = Library::open(&dir.path().join("library.db")).unwrap();
        let path = dir.path().join("local.mp4");
        let bytes = b"\x00\x00\x00\x18ftypisom";
        fs::write(&path, bytes).unwrap();
        let mut expected = video_expected(sample_lecture(), &path);
        expected.files[0].sha256 = hash_regular_file(&path).unwrap().1;
        let manifest = expected.build_manifest().unwrap();
        let job = Uuid::new_v4().to_string();
        lib.create_job(&job, JobKind::Download, expected).unwrap();
        lib.start_job(&job).unwrap();
        for replacement in [
            None,
            Some(b"\x00\x00\x00\x18ftypmp42".as_slice()),
            Some(b"short"),
        ] {
            match replacement {
                None => fs::remove_file(&path).unwrap(),
                Some(data) => fs::write(&path, data).unwrap(),
            }
            assert!(matches!(
                lib.record_manifest(&manifest),
                Err(Error::FileUnstable(_))
            ));
            assert!(matches!(
                lib.complete_job_with_manifest(&job, &manifest),
                Err(Error::JobOutputUnstable(_))
            ));
            assert!(lib.list_artifact_ids().unwrap().is_empty());
            assert_eq!(lib.get_job(&job).unwrap().status, JobStatus::Running);
        }
        fs::write(&path, bytes).unwrap();
        lib.complete_job_with_manifest(&job, &manifest).unwrap();
        assert_eq!(lib.get_job(&job).unwrap().status, JobStatus::Completed);
    }

    #[test]
    fn direct_aliases_keep_selection_columns_and_manifest_canonical() {
        let dir = tempdir().unwrap();
        let mut lib = Library::open(&dir.path().join("library.db")).unwrap();
        let path = dir.path().join("local.mp4");
        fs::write(&path, b"\x00\x00\x00\x18ftypisom").unwrap();
        let mut manifest = video_expected(sample_lecture(), &path)
            .build_manifest()
            .unwrap();
        manifest.selection.views = " FIRST ".into();
        manifest.selection.quality = " 720 ".into();
        manifest.selection.audio_format = "unused".into();
        manifest.files[0].view = "first".into();
        manifest.files[0].container = ".MP4".into();
        for repair_alias in [false, true] {
            if repair_alias {
                // Recreate a legacy row whose denormalized columns used the alias.
                lib.conn
                    .execute("UPDATE artifacts SET views='first'", [])
                    .unwrap();
            }
            lib.record_manifest(&manifest).unwrap();
            let stored = lib.get_manifest(&manifest.artifact_id).unwrap().unwrap();
            assert_eq!(stored.selection.views, "left");
            assert_eq!(stored.selection.quality, "720");
            assert_eq!(stored.selection.audio_format, "");
            assert_eq!(stored.files[0].view, "left");
            assert_eq!(stored.files[0].container, "mp4");
            let canonical: bool = lib.conn.query_row(
                "SELECT views='left' AND quality='720' AND audio_format='' FROM artifacts WHERE artifact_id=?1",
                params![manifest.artifact_id], |row| row.get(0)).unwrap();
            assert!(canonical);
        }
    }

    #[test]
    fn playback_rejects_invalid_values_and_repairs_poisoned_resume_time() {
        let dir = tempdir().unwrap();
        let mut lib = Library::open(&dir.path().join("library.db")).unwrap();
        let path = dir.path().join("local.mp4");
        fs::write(&path, b"\x00\x00\x00\x18ftypisom").unwrap();
        let manifest = video_expected(sample_lecture(), &path)
            .build_manifest()
            .unwrap();
        lib.record_manifest(&manifest).unwrap();
        let valid = PlaybackState {
            artifact_id: manifest.artifact_id,
            position_seconds: 12.0,
            duration_seconds: 0.0,
            completed: false,
            last_played_at: format_utc_nanos(Utc::now()),
        };
        let future = format_utc_nanos(Utc::now() + chrono::Duration::hours(1));
        for (pos, duration) in [
            (-1.0, 0.0),
            (1.0, -1.0),
            (f64::NAN, 1.0),
            (0.0, f64::NAN),
            (f64::INFINITY, 0.0),
            (0.0, f64::INFINITY),
            (2.0, 1.0),
        ] {
            assert!(
                lib.upsert_playback(&PlaybackState {
                    position_seconds: pos,
                    duration_seconds: duration,
                    ..valid.clone()
                })
                .is_err()
            );
        }
        for timestamp in ["0001-01-01T00:00:00Z", &future] {
            assert!(
                lib.upsert_playback(&PlaybackState {
                    last_played_at: timestamp.into(),
                    ..valid.clone()
                })
                .is_err()
            );
        }
        assert!(lib.get_playback(&valid.artifact_id).unwrap().is_none());
        lib.upsert_playback(&valid).unwrap();
        lib.conn
            .execute(
                "UPDATE playback SET position_seconds=500, last_played_at=?1",
                params![future],
            )
            .unwrap();
        lib.upsert_playback(&valid).unwrap();
        assert_eq!(
            lib.get_playback(&valid.artifact_id).unwrap().unwrap(),
            valid
        );
    }

    #[test]
    fn record_manifest_refreshes_digest_after_same_identity_same_length_rewrite() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("library.db");
        let mp4 = dir.path().join("lec.mp4");
        fs::write(&mp4, b"\x00\x00\x00\x18ftypisom").unwrap();

        let manifest = Manifest::build(BuildInput {
            lecture: sample_lecture(),
            selection: ManifestSelection {
                views: "left".into(),
                quality: "720".into(),
                audio_only: false,
                audio_format: String::new(),
            },
            files: vec![FileSpec {
                path: mp4.clone(),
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
        .unwrap();
        assert!(manifest.files[0].sha256.is_empty());
        let aid = manifest.artifact_id.clone();
        let first_sha = hash_regular_file(&mp4).unwrap().1;

        let mut lib = Library::open(&db_path).unwrap();
        lib.record_manifest(&manifest).unwrap();
        assert_eq!(
            lib.get_manifest(&aid).unwrap().unwrap().files[0].sha256,
            first_sha,
            "record_manifest must persist a digest for empty manifest hashes"
        );

        fs::write(&mp4, b"\x00\x00\x00\x18ftypmp42").unwrap();
        let second_sha = hash_regular_file(&mp4).unwrap().1;
        assert_ne!(first_sha, second_sha);
        lib.record_manifest(&manifest).unwrap();

        let verification = lib
            .verify(
                &aid,
                VerifyOptions {
                    hash: true,
                    container: true,
                    latest_materialization: false,
                },
            )
            .unwrap();
        assert!(verification.ok, "re-record must refresh the digest");
        assert_eq!(verification.files[0].sha256, second_sha);
        assert_eq!(
            lib.get_manifest(&aid).unwrap().unwrap().files[0].sha256,
            second_sha
        );
    }

    #[test]
    fn upsert_playback_drops_out_of_order_checkpoints() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("library.db");
        let mp4 = dir.path().join("playback.mp4");
        fs::write(&mp4, b"\x00\x00\x00\x18ftypisom_playback").unwrap();
        let manifest = Manifest::build(BuildInput {
            lecture: sample_lecture(),
            selection: ManifestSelection {
                views: "left".into(),
                quality: "720".into(),
                audio_only: false,
                audio_format: String::new(),
            },
            files: vec![FileSpec {
                path: mp4,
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
        .unwrap();
        let mut lib = Library::open(&db_path).unwrap();
        lib.record_manifest(&manifest).unwrap();
        let aid = manifest.artifact_id.clone();
        let newer = format_utc_nanos(Utc::now());
        let older = format_utc_nanos(Utc::now() - chrono::Duration::minutes(5));

        lib.upsert_playback(&PlaybackState {
            artifact_id: aid.clone(),
            position_seconds: 100.0,
            duration_seconds: 3600.0,
            completed: false,
            last_played_at: newer.clone(),
        })
        .unwrap();
        lib.upsert_playback(&PlaybackState {
            artifact_id: aid.clone(),
            position_seconds: 10.0,
            duration_seconds: 3600.0,
            completed: true,
            last_played_at: older,
        })
        .unwrap();
        let dropped = lib.get_playback(&aid).unwrap().unwrap();
        assert_eq!(dropped.position_seconds, 100.0);
        assert_eq!(dropped.last_played_at, newer);
        assert!(!dropped.completed);

        // Equal timestamps coalesce the furthest position and sticky completion.
        lib.upsert_playback(&PlaybackState {
            artifact_id: aid.clone(),
            position_seconds: 50.0,
            duration_seconds: 3600.0,
            completed: true,
            last_played_at: newer,
        })
        .unwrap();
        let coalesced = lib.get_playback(&aid).unwrap().unwrap();
        assert_eq!(coalesced.position_seconds, 100.0);
        assert!(coalesced.completed);
    }

    #[test]
    fn recovery_completes_valid_outputs_parks_missing_and_ignores_other_kinds() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("library.db");
        let present = dir.path().join("present.mp4");
        fs::write(&present, b"\x00\x00\x00\x18ftypisom_payload").unwrap();
        let missing = dir.path().join("missing.mp4");

        let mut complete_lecture = sample_lecture();
        complete_lecture.ttid = 1001;
        let mut missing_lecture = sample_lecture();
        missing_lecture.ttid = 1002;
        let mut download_lecture = sample_lecture();
        download_lecture.ttid = 1003;

        let mut lib = Library::open(&db_path).unwrap();
        let recovered_id = Uuid::new_v4().to_string();
        let pending_id = Uuid::new_v4().to_string();
        let untouched_id = Uuid::new_v4().to_string();
        lib.create_job(
            &recovered_id,
            JobKind::Watch,
            video_expected(complete_lecture, &present),
        )
        .unwrap();
        lib.start_job(&recovered_id).unwrap();
        lib.create_job(
            &pending_id,
            JobKind::Watch,
            video_expected(missing_lecture, &missing),
        )
        .unwrap();
        lib.start_job(&pending_id).unwrap();
        lib.create_job(
            &untouched_id,
            JobKind::Download,
            video_expected(download_lecture, &present),
        )
        .unwrap();
        lib.start_job(&untouched_id).unwrap();

        let recovery = lib.recover_interrupted_jobs(JobKind::Watch).unwrap();
        assert_eq!(recovery.recovered, vec![recovered_id.clone()]);
        assert_eq!(recovery.pending, vec![pending_id.clone()]);
        assert_eq!(recovery.artifacts.len(), 1);
        assert_eq!(
            lib.get_job(&recovered_id).unwrap().status,
            JobStatus::Completed
        );
        let parked = lib.get_job(&pending_id).unwrap();
        assert_eq!(parked.status, JobStatus::Recoverable);
        assert_eq!(parked.error_summary, "expected outputs are not yet valid");
        assert_eq!(
            lib.get_job(&untouched_id).unwrap().status,
            JobStatus::Running,
            "recovery must not claim another producer kind"
        );
    }

    #[test]
    fn claim_watch_job_reuses_matching_plan_and_supersedes_changed_outputs() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("library.db");
        let output = dir.path().join("out.mp4");
        let other = dir.path().join("out-other.mp4");
        let expected = video_expected(sample_lecture(), &output);

        let mut lib = Library::open(&db_path).unwrap();
        let first = lib.claim_watch_job(expected.clone()).unwrap();
        assert!(!first.reused);
        // A running job is only reusable after startup recovery parks it.
        lib.mark_running_jobs_recoverable(JobKind::Watch).unwrap();
        let second = lib.claim_watch_job(expected.clone()).unwrap();
        assert!(second.reused);
        assert_eq!(second.job_id, first.job_id);
        assert_eq!(lib.get_job(&first.job_id).unwrap().attempts, 2);

        lib.mark_running_jobs_recoverable(JobKind::Watch).unwrap();
        let mut changed = expected;
        changed.files[0].path = other.to_string_lossy().into_owned();
        let third = lib.claim_watch_job(changed).unwrap();
        assert!(!third.reused);
        assert_ne!(third.job_id, first.job_id);
        let superseded = lib.get_job(&first.job_id).unwrap();
        assert_eq!(superseded.status, JobStatus::Failed);
        assert_eq!(
            superseded.error_summary,
            "recoverable watch job was superseded by a new output plan"
        );
        let ranks = lib.watch_failure_ranks().unwrap();
        assert_eq!(ranks.get(&superseded.logical_artifact_id).copied(), Some(1));
    }

    #[test]
    fn claim_watch_job_does_not_reuse_a_plan_from_another_producer_or_lecture() {
        let dir = tempdir().unwrap();
        let output = dir.path().join("out.mp4");
        let expected = video_expected(sample_lecture(), &output);
        let mut lib = Library::open(&dir.path().join("library.db")).unwrap();

        let first = lib.claim_watch_job(expected.clone()).unwrap();
        lib.mark_running_jobs_recoverable(JobKind::Watch).unwrap();
        let mut upgraded = expected.clone();
        upgraded.producer.version = "9.9.9".into();
        let second = lib.claim_watch_job(upgraded).unwrap();
        assert!(!second.reused);
        assert_eq!(
            lib.get_job(&first.job_id).unwrap().status,
            JobStatus::Failed
        );

        lib.mark_running_jobs_recoverable(JobKind::Watch).unwrap();
        let mut renamed = expected;
        renamed.lecture.topic = "renamed".into();
        let third = lib.claim_watch_job(renamed).unwrap();
        assert!(!third.reused);
        assert_eq!(
            lib.get_job(&second.job_id).unwrap().status,
            JobStatus::Failed
        );
    }
}
