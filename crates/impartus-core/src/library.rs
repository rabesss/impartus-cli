//! SQLite local lecture library backed by bundled native SQLite (`rusqlite`).
//! 100% schema-compatible with `internal/library/migrations/001_initial.sql`,
//! using UTC nanosecond `Z` timestamps and `TransactionBehavior::Immediate`.

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, TransactionBehavior, params};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::artifact::Manifest;
use crate::error::{Error, Result};

const MIGRATION_001: &str = include_str!("migrations/001_initial.sql");
const CURRENT_SCHEMA_VERSION: i32 = 1;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const PLAYBACK_FUTURE_TOLERANCE: chrono::TimeDelta = chrono::TimeDelta::minutes(5);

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

fn checkpoint_time(raw: &str) -> Result<DateTime<Utc>> {
    let time = DateTime::parse_from_rfc3339(raw.trim())
        .map_err(|_| Error::InvalidSelection("lastPlayedAt must be an RFC3339 timestamp".into()))?
        .with_timezone(&Utc);
    if format_utc_nanos(time) == "0001-01-01T00:00:00.000000000Z" {
        return Err(Error::InvalidSelection("lastPlayedAt is required".into()));
    }
    Ok(time)
}

pub struct Library {
    conn: Connection,
}

impl Library {
    /// Opens or creates `library.db` with WAL verification, foreign keys, `synchronous=FULL`,
    /// `TransactionBehavior::Immediate` migrations, and symlink/permission checks.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let mut dirs = fs::DirBuilder::new();
            dirs.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                dirs.mode(0o700);
            }
            dirs.create(parent)?;
        }

        // The losing first opener must validate the winner's file too.
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(path) {
            Ok(_) => (),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.into()),
        }
        let meta = fs::symlink_metadata(path)?;
        if !meta.is_file() {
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

        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let mut conn = Connection::open_with_flags(path, flags)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;

        let pre_version: i32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if pre_version > CURRENT_SCHEMA_VERSION {
            return Err(Error::InvalidConfig(format!(
                "library.db schema version {pre_version} is newer than supported version {CURRENT_SCHEMA_VERSION}"
            )));
        }

        // Concurrent WAL upgrades can return BUSY without invoking SQLite's
        // busy handler. Retry just this step, releasing the statement each time.
        let deadline = Instant::now() + BUSY_TIMEOUT;
        let mode: String = loop {
            match conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0)) {
                Err(e)
                    if e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy)
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10))
                }
                result => break result?,
            }
        };
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(Error::InvalidConfig(format!(
                "failed to enable WAL mode (got {mode:?})"
            )));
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
        let (manifest, checked) = manifest.verified_for_storage()?;
        let now = format_utc_nanos(Utc::now());
        let produced_at = format_utc_nanos(manifest.produced_at);
        let manifest_json = serde_json::to_string(&manifest)?;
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
            WHERE artifacts.schema_version = excluded.schema_version
              AND artifacts.institute_id = excluded.institute_id
              AND artifacts.subject_id = excluded.subject_id
              AND artifacts.session_id = excluded.session_id
              AND artifacts.ttid = excluded.ttid
              AND artifacts.views = excluded.views
              AND artifacts.quality = excluded.quality
              AND artifacts.audio_only = excluded.audio_only
              AND artifacts.audio_format = excluded.audio_format",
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

        // An earlier file may have changed while we hashed the others or
        // waited for the transaction. Do not publish a stale verification.
        for (file, spec) in checked.iter().zip(&manifest.files) {
            file.check_stable(Path::new(&spec.path))?;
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

    /// Merge checkpoints under the same write lock, comparing instants rather
    /// than timestamp strings (older clients could store arbitrary offsets).
    pub fn upsert_playback(&mut self, state: &PlaybackState) -> Result<()> {
        let id = state.artifact_id.trim();
        if id.is_empty() {
            return Err(Error::InvalidSelection(
                "playback artifact ID is required".into(),
            ));
        }
        let mut position = state.position_seconds;
        let mut duration = state.duration_seconds;
        if !position.is_finite()
            || !duration.is_finite()
            || position < 0.0
            || duration < 0.0
            || (duration > 0.0 && position > duration)
        {
            return Err(Error::InvalidSelection(
                "invalid playback position or duration".into(),
            ));
        }
        let now = Utc::now();
        let time = checkpoint_time(&state.last_played_at)?;
        if time > now + PLAYBACK_FUTURE_TOLERANCE {
            return Err(Error::InvalidSelection(
                "lastPlayedAt is too far in the future".into(),
            ));
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(current) = Self::read_playback(&tx, id)? {
            let previous = checkpoint_time(&current.last_played_at)?;
            if time < previous {
                return Ok(());
            }
            if time == previous {
                position = position.max(current.position_seconds);
                duration = duration.max(current.duration_seconds);
                // A checkpoint with unknown duration can be further along
                // than the other writer's estimate. Keep duration unknown.
                if position > duration {
                    duration = 0.0;
                }
            }
        }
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
                id,
                position,
                duration,
                state.completed,
                format_utc_nanos(time),
                format_utc_nanos(now),
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn get_playback(&self, artifact_id: &str) -> Result<Option<PlaybackState>> {
        Self::read_playback(&self.conn, artifact_id.trim())
    }

    fn read_playback(conn: &Connection, artifact_id: &str) -> Result<Option<PlaybackState>> {
        conn.query_row(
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

    const ABC_DIGEST: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn fixture(dir: &Path) -> Manifest {
        let path = dir.join("fixture.bin");
        fs::write(&path, b"abc").unwrap();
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
        Manifest {
            schema_version: SCHEMA_VERSION_V1,
            artifact_id: id.artifact_id().unwrap(),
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
                path: path.to_str().unwrap().to_owned(),
                role: "video".into(),
                view: "left".into(),
                container: "mp4".into(),
                bytes: 3,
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
    fn verified_manifest_uses_go_identity_and_preserves_immutable_metadata() {
        let dir = tempdir().unwrap();
        let mut lib = Library::open(&dir.path().join("library.db")).unwrap();
        let canonical = fixture(dir.path());
        let id = &canonical.artifact_id;
        // internal/artifact.NewID for this fixture.
        assert_eq!(
            id,
            "impartus:v1:NtOPbgfn6uWAjYXjyJMSQIiEVoktzfYWB8530P4hO58"
        );
        let mut alias = canonical.clone();
        alias.selection.views = " FIRST ".into();
        alias.selection.quality = " 720 ".into();
        alias.selection.audio_format = "mp3".into();
        alias.files[0].view = "FIRST".into();
        alias.files[0].sha256 = ABC_DIGEST.to_uppercase();
        lib.record_manifest(&alias).unwrap();
        let row: (String, String, bool, String) = lib
            .conn
            .query_row(
                "SELECT views, quality, audio_only, audio_format FROM artifacts",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(row, ("left".into(), "720".into(), false, String::new()));
        let saved = lib.get_manifest(id).unwrap().unwrap();
        assert_eq!(saved.selection, canonical.selection);
        assert_eq!(saved.files[0].view, "left");
        assert_eq!(saved.files[0].sha256, ABC_DIGEST);
        lib.record_manifest(&canonical).unwrap();
        assert_eq!(lib.get_manifest(id).unwrap().unwrap(), saved);
        assert_eq!(lib.list_artifact_ids().unwrap(), std::slice::from_ref(id));

        lib.conn
            .execute("UPDATE artifacts SET quality='450'", [])
            .unwrap();
        alias.lecture.topic = "Do not replace".into();
        assert!(lib.record_manifest(&alias).is_err());
        assert_eq!(lib.get_manifest(id).unwrap().unwrap(), saved);
    }

    #[test]
    fn missing_or_mismatched_files_never_publish_or_refresh_verification() {
        let dir = tempdir().unwrap();
        let mut lib = Library::open(&dir.path().join("library.db")).unwrap();
        let mut manifest = fixture(dir.path());
        let mut missing = manifest.files[0].clone();
        missing.path = dir.path().join("absent.bin").to_str().unwrap().to_owned();
        manifest.files.push(missing);
        assert!(lib.record_manifest(&manifest).is_err());
        assert!(lib.list_artifact_ids().unwrap().is_empty());
        manifest.files.pop();
        lib.record_manifest(&manifest).unwrap();
        let saved = lib.get_manifest(&manifest.artifact_id).unwrap().unwrap();
        assert_eq!(saved.files[0].sha256, ABC_DIGEST);
        lib.conn
            .execute(
                "UPDATE artifact_files SET present=0, last_verified_at=NULL",
                [],
            )
            .unwrap();
        manifest.lecture.topic = "Not verified".into();
        manifest.files[0].bytes = 4;
        assert!(lib.record_manifest(&manifest).is_err());
        manifest.files[0].bytes = 3;
        for pin in ["malformed".to_string(), "0".repeat(64)] {
            manifest.files[0].sha256 = pin;
            assert!(lib.record_manifest(&manifest).is_err());
        }
        fs::remove_file(&manifest.files[0].path).unwrap();
        assert!(lib.record_manifest(&saved).is_err());
        assert_eq!(
            lib.get_manifest(&manifest.artifact_id).unwrap().unwrap(),
            saved
        );
        let prior: bool = lib
            .conn
            .query_row(
                "SELECT present=0 AND last_verified_at IS NULL AND sha256=?1 FROM artifact_files",
                [ABC_DIGEST],
                |r| r.get(0),
            )
            .unwrap();
        assert!(prior);
    }

    #[test]
    fn playback_orders_instants_and_merges_ties_without_losing_completion() {
        let dir = tempdir().unwrap();
        let mut lib = Library::open(&dir.path().join("library.db")).unwrap();
        let manifest = fixture(dir.path());
        lib.record_manifest(&manifest).unwrap();
        let id = &manifest.artifact_id;
        let mut state = PlaybackState {
            artifact_id: format!(" {id} "),
            position_seconds: 8.0,
            duration_seconds: 0.0,
            completed: false,
            last_played_at: "2025-01-01T01:00:00+01:00".into(),
        };
        lib.upsert_playback(&state).unwrap();
        let original = lib.get_playback(id).unwrap().unwrap();
        assert_eq!(original.last_played_at, "2025-01-01T00:00:00.000000000Z");
        state.position_seconds = 4.0;
        state.duration_seconds = 6.0;
        state.completed = true;
        state.last_played_at = "2025-01-01T01:59:59.999999999+02:00".into();
        lib.upsert_playback(&state).unwrap();
        assert_eq!(lib.get_playback(id).unwrap().unwrap(), original);

        state.last_played_at = "2025-01-01T00:00:00Z".into();
        lib.upsert_playback(&state).unwrap();
        let tied = lib.get_playback(id).unwrap().unwrap();
        assert_eq!(
            (tied.position_seconds, tied.duration_seconds, tied.completed),
            (8.0, 0.0, true)
        );
        state.completed = false;
        state.last_played_at = "2025-01-01T00:00:00.000000001Z".into();
        lib.upsert_playback(&state).unwrap();
        let later = lib.get_playback(id).unwrap().unwrap();
        assert_eq!(
            (
                later.position_seconds,
                later.duration_seconds,
                later.completed
            ),
            (4.0, 6.0, true)
        );
    }

    #[test]
    fn invalid_playback_does_not_poison_resume_state() {
        let dir = tempdir().unwrap();
        let mut lib = Library::open(&dir.path().join("library.db")).unwrap();
        let manifest = fixture(dir.path());
        lib.record_manifest(&manifest).unwrap();
        let state = PlaybackState {
            artifact_id: manifest.artifact_id,
            position_seconds: 1.0,
            duration_seconds: 2.0,
            completed: false,
            last_played_at: format_utc_nanos(Utc::now()),
        };
        for (position_seconds, duration_seconds) in [
            (-1.0, 2.0),
            (1.0, -1.0),
            (3.0, 2.0),
            (f64::NAN, 2.0),
            (0.0, f64::INFINITY),
        ] {
            assert!(
                lib.upsert_playback(&PlaybackState {
                    position_seconds,
                    duration_seconds,
                    ..state.clone()
                })
                .is_err()
            );
        }
        for last_played_at in [
            "invalid".into(),
            "0001-01-01T00:00:00Z".into(),
            format_utc_nanos(Utc::now() + chrono::TimeDelta::minutes(6)),
        ] {
            assert!(
                lib.upsert_playback(&PlaybackState {
                    last_played_at,
                    ..state.clone()
                })
                .is_err()
            );
        }
        assert!(lib.get_playback(&state.artifact_id).unwrap().is_none());
    }

    #[test]
    fn concurrent_first_opens_share_one_migration() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("new/library.db");
        let ready = std::sync::Barrier::new(6);
        std::thread::scope(|threads| {
            for _ in 0..6 {
                threads.spawn(|| {
                    ready.wait();
                    let lib = Library::open(&path).unwrap();
                    assert!(lib.list_artifact_ids().unwrap().is_empty());
                });
            }
        });
    }

    #[cfg(unix)]
    #[test]
    fn existing_database_must_be_regular_and_private() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempdir().unwrap();
        let path = dir.path().join("library.db");
        Library::open(&path).unwrap();
        let link = dir.path().join("link.db");
        symlink(&path, &link).unwrap();
        assert!(Library::open(&link).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Library::open(&path).is_err());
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
