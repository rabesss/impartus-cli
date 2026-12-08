//! SQLite local lecture library backed by bundled native SQLite (`rusqlite`).
//! 100% schema-compatible with `internal/library/migrations/001_initial.sql`,
//! using UTC nanosecond `Z` timestamps and `TransactionBehavior::Immediate`.

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::artifact::Manifest;
use crate::error::{Error, Result};

const MIGRATION_001: &str = include_str!("migrations/001_initial.sql");
const CURRENT_SCHEMA_VERSION: i32 = 1;

fn format_utc_nanos(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlaybackState {
    pub artifact_id: String,
    pub position_seconds: f64,
    pub duration_seconds: f64,
    pub completed: bool,
    pub last_played_at: String,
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

        // Re-check user_version inside an IMMEDIATE transaction to prevent first-open migration races.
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

    /// Upserts a completed manifest and all materialized file rows atomically.
    pub fn record_manifest(&mut self, manifest: &Manifest) -> Result<()> {
        manifest.validate()?;
        let now = format_utc_nanos(Utc::now());
        let produced_at = format_utc_nanos(manifest.produced_at);
        let manifest_json = serde_json::to_string(manifest)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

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

    pub async fn record_manifest(&self, manifest: Manifest) -> Result<()> {
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = inner
                .lock()
                .map_err(|_| Error::InvalidConfig("library mutex poisoned".into()))?;
            guard.record_manifest(&manifest)
        })
        .await
        .map_err(|e| Error::InvalidConfig(e.to_string()))?
    }

    pub async fn list_artifact_ids(&self) -> Result<Vec<String>> {
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let guard = inner
                .lock()
                .map_err(|_| Error::InvalidConfig("library mutex poisoned".into()))?;
            guard.list_artifact_ids()
        })
        .await
        .map_err(|e| Error::InvalidConfig(e.to_string()))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifact::{
        Identity, ManifestFile, ManifestLecture, ManifestSelection, Producer, SCHEMA_VERSION_V1,
    };
    use crate::selection::{Quality, View};
    use tempfile::tempdir;

    #[test]
    fn opens_migrates_records_manifest_and_sticky_playback() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("library.db");
        let mut lib = Library::open(&db_path).unwrap();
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
            lecture: ManifestLecture {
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
            },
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

        // Sticky playback completion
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
