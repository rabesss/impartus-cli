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
    Identity, Manifest, ManifestLecture, ManifestSelection, Producer, hash_regular_file,
    is_allowed_container, is_valid_sha256_hex, normalize_absolute_file_path, normalize_container,
    open_completed_file, stream_sha256, validate_stable_file, verify_container_signature,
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
        if let Ok(meta) = fs::symlink_metadata(path) {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(Error::InvalidConfig(
                    "library.db path must not be a symlink or non-regular file".into(),
                ));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if meta.permissions().mode() & 0o077 != 0 {
                    return Err(Error::InvalidConfig(
                        "library.db has group/world permissions; tighten to 0600".into(),
                    ));
                }
            }
        }

        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            if !parent.exists() {
                fs::create_dir_all(parent)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
                }
            }
        }

        let existed = path.exists();
        if !existed {
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                let _ = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(path)?;
            }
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
    pub fn record_manifest(&mut self, manifest: &Manifest) -> Result<()> {
        manifest.validate()?;
        let now = format_utc_nanos(Utc::now());
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        upsert_manifest_tx(&tx, manifest, &now)?;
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

    pub fn upsert_playback(&mut self, state: &PlaybackState) -> Result<()> {
        let now = format_utc_nanos(Utc::now());
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO playback (artifact_id, position_seconds, duration_seconds, completed, last_played_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(artifact_id) DO UPDATE SET
               position_seconds = excluded.position_seconds,
               duration_seconds = excluded.duration_seconds,
               completed = CASE WHEN playback.completed = 1 THEN 1 ELSE excluded.completed END,
               last_played_at = excluded.last_played_at,
               updated_at = excluded.updated_at",
            params![
                state.artifact_id,
                state.position_seconds.max(0.0),
                state.duration_seconds.max(0.0),
                if state.completed { 1 } else { 0 },
                state.last_played_at,
                now,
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

        // Backfill any empty file hashes with stability checks before opening the write txn.
        let mut materialized = manifest.clone();
        for f in &mut materialized.files {
            if f.sha256.is_empty() {
                let path = Path::new(&f.path);
                let (bytes, sha) = hash_regular_file(path).map_err(|e| {
                    Error::JobOutputUnstable(format!("failed to hash {}: {e}", f.path))
                })?;
                if bytes != f.bytes {
                    return Err(Error::JobOutputUnstable(format!(
                        "size drift on {}: expected {}, got {bytes}",
                        f.path, f.bytes
                    )));
                }
                f.sha256 = sha;
            }
        }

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

    /// Marks any `running` jobs as `recoverable` on startup (never implicit on open).
    pub fn mark_running_jobs_recoverable(&mut self) -> Result<usize> {
        let now = format_utc_nanos(Utc::now());
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let count = tx.execute(
            "UPDATE jobs SET status = 'recoverable', updated_at = ?1 WHERE status = 'running'",
            params![now],
        )?;
        tx.commit()?;
        Ok(count)
    }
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
                sha256 = CASE WHEN excluded.sha256 != '' THEN excluded.sha256 ELSE artifact_files.sha256 END,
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

    if opts.container {
        if let Err(e) = verify_container_signature(&mut file, path, &row.container) {
            fv.status = match e {
                Error::ContainerMismatch { .. } => FileStatus::ContainerMismatch,
                _ => FileStatus::Unreadable,
            };
            fv.error = e.to_string();
            return fv;
        }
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

    pub async fn mark_running_jobs_recoverable(&self) -> Result<usize> {
        self.with_lib(|lib| lib.mark_running_jobs_recoverable())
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
    use tempfile::tempdir;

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
                path: "/tmp/lecture_1.mp4".into(),
                role: "video".into(),
                view: "left".into(),
                container: "mp4".into(),
                bytes: 12345,
                sha256: "a".repeat(64),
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
        assert_eq!(lib.mark_running_jobs_recoverable().unwrap(), 1);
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
}
