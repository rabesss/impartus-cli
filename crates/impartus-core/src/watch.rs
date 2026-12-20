//! Durable lecture polling watcher.
//!
//! Coordinates exclusive execution via `lockfile::LockFile`, recovers interrupted
//! `running` jobs on startup, skips verified existing artifacts unless `--force`,
//! bounds per-cycle downloads, retries never-failed lectures before lectures that
//! already failed, honors cancellation during active work, and emits v1 NDJSON
//! events when configured.

use chrono::Utc;
use serde::Serialize;
use std::collections::HashMap;
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::watch;
use uuid::Uuid;

use crate::artifact::{Identity, Manifest, ManifestLecture, ManifestSelection, Producer};
use crate::client::ImpartusClient;
use crate::config::{Config, WatchTarget};
use crate::downloader::{DownloadLectureOptions, download_lecture, plan_join_result};
use crate::error::{Error, Result};
use crate::events::{Event, EventLecture, EventTarget, EventType, EventWriter, scrub_text};
use crate::library::{
    ClaimedWatchJob, ExpectedArtifact, JobKind, Library, VerifyOptions, prepare_private_state_dir,
};
use crate::lockfile::LockFile;
use crate::models::{Course, Lecture};
use crate::selection::{AudioFormat, Quality, View};

#[derive(Debug, Clone)]
pub struct WatchOptions {
    pub targets: Vec<WatchTarget>,
    pub once: bool,
    pub dry_run: bool,
    pub force: bool,
    pub interval: Duration,
    pub max_lectures_per_cycle: usize,
    pub max_retries: usize,
    pub library_path: PathBuf,
    pub ffmpeg_bin: Option<PathBuf>,
    pub producer: Producer,
    pub job_id: String,
}

impl Default for WatchOptions {
    fn default() -> Self {
        Self {
            targets: Vec::new(),
            once: true,
            dry_run: false,
            force: false,
            interval: Duration::from_secs(300),
            max_lectures_per_cycle: 3,
            max_retries: 3,
            library_path: crate::config::default_library_path(),
            ffmpeg_bin: None,
            producer: Producer {
                name: "impartus-cli".into(),
                version: crate::VERSION.into(),
            },
            job_id: Uuid::new_v4().to_string(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CycleResult {
    pub listed: usize,
    pub new: usize,
    pub skipped: usize,
    pub downloaded: usize,
    pub failed: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recovered: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub dry_run: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub canceled: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<Manifest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Runs one or more durable watch cycles until `once` completes or `cancel_rx` signals `true`.
///
/// Applies the watcher's bandwidth-efficient media selection
/// (`audioOnly=true`, `skipNoAudio=true`, `quality/views/audioFormat` from `watch`)
/// to the top-level downloader configuration before any job is planned.
pub async fn run_watch<W: Write + Send>(
    cfg: &Config,
    client: &ImpartusClient,
    mut opts: WatchOptions,
    mut event_writer: Option<&mut EventWriter<W>>,
    mut cancel_rx: Option<watch::Receiver<bool>>,
) -> Result<CycleResult> {
    if opts.targets.is_empty() {
        opts.targets = cfg.watch.targets.clone();
    }
    if opts.targets.is_empty() {
        return Err(Error::InvalidConfig(
            "watch requires at least one target (--subject/-s and --session/-S or watch.targets)"
                .into(),
        ));
    }
    if let Some(target) = opts
        .targets
        .iter()
        .find(|t| t.subject_id <= 0 || t.session_id <= 0)
    {
        return Err(Error::InvalidConfig(format!(
            "watch target subjectId and sessionId must be positive (subject={} session={})",
            target.subject_id, target.session_id
        )));
    }
    if opts.job_id.trim().is_empty() {
        opts.job_id = Uuid::new_v4().to_string();
    }
    let effective = watch_effective_config(cfg)?;
    let once = opts.once || opts.dry_run || opts.force;
    let state_dir = opts
        .library_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    prepare_private_state_dir(state_dir)?;
    let lock_path = state_dir.join("watch.lock");
    let _lock = LockFile::try_acquire(&lock_path)?;
    let mut lib = Library::open(&opts.library_path)?;

    let mut recovered = Vec::new();
    let mut recovered_artifacts = Vec::new();
    if !opts.dry_run {
        let recovery = lib.recover_interrupted_jobs(JobKind::Watch)?;
        recovered = recovery.recovered;
        recovered_artifacts = recovery.artifacts;
    }

    if let Some(writer) = event_writer.as_deref_mut() {
        let mut ev = Event::new(EventType::JobStarted, &opts.job_id, "watch");
        ev.status = "running".into();
        writer.emit(ev)?;
        for recovered_artifact in &recovered_artifacts {
            let manifest = &recovered_artifact.manifest;
            let mut ev = Event::new(EventType::LectureCompleted, &opts.job_id, "watch");
            ev.artifact_id = manifest.artifact_id.clone();
            ev.artifact = Some(manifest.clone());
            ev.target = Some(EventTarget {
                subject_id: manifest.lecture.subject_id,
                session_id: manifest.lecture.session_id,
                label: String::new(),
            });
            ev.lecture = Some(EventLecture {
                ttid: manifest.lecture.ttid,
                seq_no: manifest.lecture.seq_no,
                topic: manifest.lecture.topic.clone(),
            });
            ev.outputs = manifest.files.iter().map(|f| f.path.clone()).collect();
            ev.details = Some(serde_json::json!({
                "libraryJobId": recovered_artifact.job_id,
                "recovered": true,
            }));
            writer.emit(ev)?;
        }
    }

    let mut latest = CycleResult {
        dry_run: opts.dry_run,
        recovered: recovered.clone(),
        ..Default::default()
    };
    let mut failure_ranks: HashMap<String, i64> = HashMap::new();
    loop {
        if cancellation_requested(&cancel_rx) {
            latest.canceled = true;
            break;
        }
        let outcome = run_watch_cycle_inner(
            &effective,
            client,
            &mut lib,
            &opts,
            event_writer.as_deref_mut(),
            &mut cancel_rx,
            &mut failure_ranks,
        )
        .await;
        match outcome {
            Ok(outcome) => {
                latest = outcome.result;
                latest.recovered = recovered.clone();
                if outcome.canceled {
                    latest.canceled = true;
                    break;
                }
            }
            Err(err) => {
                if let Some(writer) = event_writer.as_deref_mut() {
                    let summary = scrub_text(&err.to_string());
                    let _ =
                        writer.emit(Event::failure(&opts.job_id, "watch", &summary, Utc::now()));
                }
                return Err(err);
            }
        }
        if once {
            break;
        }
        let interval = opts.interval.max(Duration::from_secs(1));
        match cancel_rx.as_mut() {
            Some(rx) => {
                tokio::select! {
                    _ = tokio::time::sleep(interval) => {}
                    _ = wait_for_cancel(rx) => {
                        latest.canceled = true;
                        break;
                    }
                }
            }
            None => tokio::time::sleep(interval).await,
        }
    }
    latest.recovered = recovered;

    if let Some(writer) = event_writer {
        if latest.canceled {
            writer.emit(Event::cancellation(
                &opts.job_id,
                "watch",
                "watch canceled",
                Utc::now(),
            ))?;
        } else if latest.failed > 0 {
            let summary = latest
                .errors
                .first()
                .cloned()
                .unwrap_or_else(|| format!("{} lecture(s) failed", latest.failed));
            writer.emit(Event::failure(&opts.job_id, "watch", &summary, Utc::now()))?;
        } else {
            let mut ev = Event::new(EventType::JobCompleted, &opts.job_id, "watch");
            ev.status = "completed".into();
            ev.artifacts = latest.artifacts.clone();
            ev.outputs = latest.outputs.clone();
            writer.emit(ev)?;
        }
    }

    Ok(latest)
}

/// Runs a single durable watch cycle across all configured targets.
pub async fn run_watch_cycle<W: Write + Send>(
    cfg: &Config,
    client: &ImpartusClient,
    lib: &mut Library,
    opts: &WatchOptions,
    event_writer: Option<&mut EventWriter<W>>,
) -> Result<CycleResult> {
    let mut cancel_rx = None;
    let mut failure_ranks = HashMap::new();
    let effective = watch_effective_config(cfg)?;
    let outcome = run_watch_cycle_inner(
        &effective,
        client,
        lib,
        opts,
        event_writer,
        &mut cancel_rx,
        &mut failure_ranks,
    )
    .await?;
    Ok(outcome.result)
}

/// Copies the watcher's media selection onto a fresh top-level configuration so
/// job identity, playlist selection, and downloader output all agree.
fn watch_effective_config(cfg: &Config) -> Result<Config> {
    let mut effective = cfg.clone();
    effective.audio_only = true;
    effective.skip_no_audio = true;
    effective.quality = cfg.watch.quality.trim().to_string();
    effective.views = cfg.watch.views.trim().to_string();
    effective.audio_format = cfg.watch.audio_format.trim().to_string();
    let _: Quality = effective.quality.parse()?;
    let _: View = effective.views.parse()?;
    let _: AudioFormat = effective.audio_format.parse()?;
    Ok(effective)
}

struct WatchCycleOutcome {
    result: CycleResult,
    canceled: bool,
}

struct CycleCandidate {
    target_index: usize,
    lecture: Lecture,
    artifact_id: String,
    failure_rank: i64,
}

async fn run_watch_cycle_inner<W: Write + Send>(
    cfg: &Config,
    client: &ImpartusClient,
    lib: &mut Library,
    opts: &WatchOptions,
    mut event_writer: Option<&mut EventWriter<W>>,
    cancel_rx: &mut Option<watch::Receiver<bool>>,
    in_memory_ranks: &mut HashMap<String, i64>,
) -> Result<WatchCycleOutcome> {
    let mut result = CycleResult {
        dry_run: opts.dry_run,
        ..Default::default()
    };
    let quality: Quality = cfg.parsed_quality()?;
    let views: View = cfg.parsed_view()?;
    let audio_format = if cfg.audio_only {
        Some(cfg.parsed_audio_format()?)
    } else {
        None
    };
    let budget = opts.max_lectures_per_cycle.max(1);
    let durable_ranks = lib.watch_failure_ranks()?;
    let mut candidates: Vec<CycleCandidate> = Vec::new();
    let mut catalog: Option<Vec<Course>> = None;

    for (target_index, target) in opts.targets.iter().enumerate() {
        if cancellation_requested(cancel_rx) {
            return Ok(WatchCycleOutcome {
                result,
                canceled: true,
            });
        }
        let mut lectures = match cancelable(
            cancel_rx,
            client.get_lectures(target.subject_id, target.session_id),
        )
        .await
        {
            Some(Ok(lectures)) => lectures,
            Some(Err(e)) => {
                result.failed += 1;
                result.errors.push(scrub_text(&e.to_string()));
                continue;
            }
            None => {
                return Ok(WatchCycleOutcome {
                    result,
                    canceled: true,
                });
            }
        };
        // Chronological order, oldest first.
        lectures.reverse();
        result.listed += lectures.len();

        // A course catalog lookup is only required when every listed lecture omits
        // its institute; a unique upstream institute already scopes the target.
        let has_known_institute = lectures.iter().any(|l| l.institute_id > 0);
        let has_missing_institute = lectures.iter().any(|l| l.institute_id <= 0);
        if has_missing_institute && !has_known_institute && catalog.is_none() {
            match cancelable(cancel_rx, client.get_courses()).await {
                Some(Ok(courses)) => catalog = Some(courses),
                Some(Err(e)) => {
                    result.failed += 1;
                    result.errors.push(scrub_text(&e.to_string()));
                    continue;
                }
                None => {
                    return Ok(WatchCycleOutcome {
                        result,
                        canceled: true,
                    });
                }
            }
        }
        if let Err(e) =
            resolve_target_institute(target, &mut lectures, catalog.as_deref().unwrap_or(&[]))
        {
            result.failed += 1;
            result.errors.push(scrub_text(&e.to_string()));
            continue;
        }

        for lecture in lectures {
            if cfg.skip_no_audio && lecture.no_audio == 1 {
                result.skipped += 1;
                continue;
            }
            let identity = Identity {
                institute_id: lecture.institute_id,
                subject_id: lecture.subject_id,
                session_id: lecture.session_id,
                ttid: lecture.ttid,
                audio_only: cfg.audio_only,
                views,
                quality,
                audio_format,
            };
            let artifact_id = match identity.artifact_id() {
                Ok(id) => id,
                Err(e) => {
                    result.failed += 1;
                    result.errors.push(scrub_text(&e.to_string()));
                    continue;
                }
            };
            let failure_rank = durable_ranks.get(&artifact_id).copied().unwrap_or(0)
                + in_memory_ranks.get(&artifact_id).copied().unwrap_or(0);
            candidates.push(CycleCandidate {
                target_index,
                lecture,
                artifact_id,
                failure_rank,
            });
        }
    }

    // Retry fairness: lectures that have never permanently failed go first so a
    // few old failing lectures cannot consume the whole budget every cycle.
    candidates.sort_by_key(|c| (c.failure_rank, c.target_index));

    let mut attempted = 0usize;
    for candidate in candidates {
        if cancellation_requested(cancel_rx) {
            return Ok(WatchCycleOutcome {
                result,
                canceled: true,
            });
        }
        if !opts.force && is_verified_in_library(lib, &candidate.artifact_id)? {
            result.skipped += 1;
            continue;
        }
        if attempted >= budget {
            result.skipped += 1;
            continue;
        }
        attempted += 1;
        result.new += 1;
        if opts.dry_run {
            continue;
        }

        let target = &opts.targets[candidate.target_index];
        match process_watch_lecture(
            cfg,
            client,
            lib,
            opts,
            target,
            &candidate.lecture,
            &candidate.artifact_id,
            event_writer.as_deref_mut(),
            cancel_rx,
        )
        .await?
        {
            LectureOutcome::Completed(manifest) => {
                in_memory_ranks.remove(&candidate.artifact_id);
                for f in &manifest.files {
                    result.outputs.push(f.path.clone());
                }
                result.artifacts.push(manifest);
                result.downloaded += 1;
            }
            LectureOutcome::Failed(e) => {
                *in_memory_ranks
                    .entry(candidate.artifact_id.clone())
                    .or_insert(0) += 1;
                result.failed += 1;
                result.errors.push(scrub_text(&e.to_string()));
            }
            LectureOutcome::Canceled => {
                return Ok(WatchCycleOutcome {
                    result,
                    canceled: true,
                });
            }
        }
    }

    Ok(WatchCycleOutcome {
        result,
        canceled: false,
    })
}

/// Applies the target's subject/session scope and fills omitted institute scope
/// from a unique upstream value or the unambiguous course catalog entry.
fn resolve_target_institute(
    target: &WatchTarget,
    lectures: &mut [Lecture],
    catalog: &[Course],
) -> Result<()> {
    let mut known: Option<i64> = None;
    let mut missing = false;
    for lecture in lectures.iter() {
        if lecture.subject_id > 0 && lecture.subject_id != target.subject_id {
            return Err(Error::InvalidSelection(format!(
                "subject scope mismatch for lecture {}",
                lecture.ttid
            )));
        }
        if lecture.session_id > 0 && lecture.session_id != target.session_id {
            return Err(Error::InvalidSelection(format!(
                "session scope mismatch for lecture {}",
                lecture.ttid
            )));
        }
        if lecture.institute_id > 0 {
            match known {
                Some(existing) if existing != lecture.institute_id => {
                    return Err(Error::InvalidSelection(
                        "ambiguous institute scope for selected lectures".into(),
                    ));
                }
                _ => known = Some(lecture.institute_id),
            }
        } else {
            missing = true;
        }
    }

    let mut institute_id = known.unwrap_or(0);
    if missing && institute_id == 0 {
        let mut found: Option<i64> = None;
        for course in catalog {
            if course.subject_id == target.subject_id
                && course.session_id == target.session_id
                && course.institute_id > 0
            {
                match found {
                    Some(existing) if existing != course.institute_id => {
                        return Err(Error::InvalidSelection(
                            "ambiguous institute scope for selected lectures".into(),
                        ));
                    }
                    _ => found = Some(course.institute_id),
                }
            }
        }
        institute_id = found.ok_or_else(|| {
            Error::InvalidSelection(format!(
                "cannot resolve institute scope for subject={} session={}",
                target.subject_id, target.session_id
            ))
        })?;
    }

    for lecture in lectures.iter_mut() {
        lecture.subject_id = target.subject_id;
        lecture.session_id = target.session_id;
        if lecture.institute_id <= 0 {
            lecture.institute_id = institute_id;
        }
    }
    Ok(())
}

fn is_verified_in_library(lib: &mut Library, artifact_id: &str) -> Result<bool> {
    if lib.get_manifest(artifact_id)?.is_none() {
        return Ok(false);
    }
    let verification = lib.verify(
        artifact_id,
        VerifyOptions {
            hash: false,
            container: false,
            latest_materialization: true,
        },
    )?;
    Ok(verification.ok)
}

// The completed manifest is the dominant success payload and is moved out
// immediately; boxing it would only add an allocation per downloaded lecture.
#[allow(clippy::large_enum_variant)]
enum LectureOutcome {
    Completed(Manifest),
    Failed(Error),
    Canceled,
}

#[allow(clippy::too_many_arguments)]
async fn process_watch_lecture<W: Write + Send>(
    cfg: &Config,
    client: &ImpartusClient,
    lib: &mut Library,
    opts: &WatchOptions,
    target: &WatchTarget,
    lecture: &Lecture,
    artifact_id: &str,
    mut event_writer: Option<&mut EventWriter<W>>,
    cancel_rx: &mut Option<watch::Receiver<bool>>,
) -> Result<LectureOutcome> {
    let quality: Quality = cfg.parsed_quality()?;
    let views: View = cfg.parsed_view()?;
    let audio_format = if cfg.audio_only {
        Some(cfg.parsed_audio_format()?)
    } else {
        None
    };

    if cancellation_requested(cancel_rx) {
        return Ok(LectureOutcome::Canceled);
    }
    let playlist = match cancelable(
        cancel_rx,
        client.fetch_lecture_playlist(lecture, quality, cfg.audio_only),
    )
    .await
    {
        Some(Ok(playlist)) => playlist,
        Some(Err(e)) => return Ok(LectureOutcome::Failed(e)),
        None => return Ok(LectureOutcome::Canceled),
    };
    let plan = match plan_join_result(cfg, &playlist) {
        Ok(plan) => plan,
        Err(e) => return Ok(LectureOutcome::Failed(e)),
    };

    let institute_id = if lecture.institute_id > 0 {
        lecture.institute_id
    } else if playlist.institute_id > 0 {
        playlist.institute_id
    } else {
        return Ok(LectureOutcome::Failed(Error::InvalidSelection(format!(
            "cannot resolve institute scope for lecture {}",
            lecture.ttid
        ))));
    };
    if playlist.institute_id > 0 && playlist.institute_id != institute_id {
        return Ok(LectureOutcome::Failed(Error::InvalidSelection(format!(
            "institute scope mismatch for lecture {}",
            lecture.ttid
        ))));
    }
    if playlist.subject_id > 0 && playlist.subject_id != lecture.subject_id {
        return Ok(LectureOutcome::Failed(Error::InvalidSelection(format!(
            "subject scope mismatch for lecture {}",
            lecture.ttid
        ))));
    }
    if playlist.session_id > 0 && playlist.session_id != lecture.session_id {
        return Ok(LectureOutcome::Failed(Error::InvalidSelection(format!(
            "session scope mismatch for lecture {}",
            lecture.ttid
        ))));
    }

    let expected = ExpectedArtifact {
        lecture: ManifestLecture {
            ttid: lecture.ttid,
            institute_id,
            subject_id: lecture.subject_id,
            session_id: lecture.session_id,
            seq_no: lecture.seq_no,
            topic: lecture.topic.clone(),
            start_time: lecture.start_time.clone(),
            duration_seconds: lecture.actual_duration,
            professor: lecture.professor_name.clone(),
            institute: lecture.institute.clone(),
            no_audio: lecture.no_audio == 1,
        },
        selection: ManifestSelection {
            views: views.as_str().to_string(),
            quality: quality.as_str().to_string(),
            audio_only: cfg.audio_only,
            audio_format: audio_format
                .map(|f| f.as_str().to_string())
                .unwrap_or_default(),
        },
        files: match plan.expected_files(cfg.audio_only) {
            Ok(files) => files,
            Err(e) => return Ok(LectureOutcome::Failed(e)),
        },
        produced_at: Utc::now(),
        producer: opts.producer.clone(),
    };

    // Reuse a matching pending/recoverable job so a crash after publishing can
    // finish durably instead of downloading the lecture again.
    let ClaimedWatchJob {
        job_id,
        expected: claimed_expected,
        ..
    } = lib.claim_watch_job(expected)?;
    let produced_at = claimed_expected.produced_at;

    if let Some(writer) = event_writer.as_deref_mut() {
        let mut ev = Event::new(EventType::LectureStarted, &opts.job_id, "watch");
        ev.artifact_id = artifact_id.to_string();
        ev.target = Some(EventTarget {
            subject_id: target.subject_id,
            session_id: target.session_id,
            label: target.label.clone(),
        });
        ev.lecture = Some(EventLecture {
            ttid: lecture.ttid,
            seq_no: lecture.seq_no,
            topic: lecture.topic.clone(),
        });
        if let Err(e) = writer.emit(ev) {
            let _ = lib.fail_job(&job_id, &e.to_string());
            return Err(e);
        }
    }

    let max_attempts = opts.max_retries.max(1);
    let mut last_err = None;
    for attempt in 1..=max_attempts {
        if cancellation_requested(cancel_rx) {
            lib.cancel_job(&job_id)?;
            return Ok(LectureOutcome::Canceled);
        }
        let download = download_lecture(
            client,
            cfg,
            lecture,
            DownloadLectureOptions {
                pre_parsed: Some(&playlist),
                ffmpeg_bin: opts.ffmpeg_bin.as_deref(),
                producer: opts.producer.clone(),
                produced_at: Some(produced_at),
                events: None,
            },
        );
        match cancelable(cancel_rx, download).await {
            None => {
                lib.cancel_job(&job_id)?;
                return Ok(LectureOutcome::Canceled);
            }
            Some(Ok(done)) => {
                if let Err(e) = lib.complete_job_with_manifest(&job_id, &done.manifest) {
                    last_err = Some(e);
                    break;
                }
                if let Some(writer) = event_writer.as_deref_mut() {
                    let mut ev = Event::new(EventType::LectureCompleted, &opts.job_id, "watch");
                    ev.artifact_id = done.manifest.artifact_id.clone();
                    ev.artifact = Some(done.manifest.clone());
                    ev.outputs = done.manifest.files.iter().map(|f| f.path.clone()).collect();
                    writer.emit(ev)?;
                }
                return Ok(LectureOutcome::Completed(done.manifest));
            }
            Some(Err(e)) => {
                // A strict-origin refusal is a policy decision, so a retry
                // would fail the same way.
                let permanent = matches!(e, Error::StrictMediaOriginRefused { .. });
                last_err = Some(e);
                if permanent {
                    break;
                }
                if attempt < max_attempts {
                    let backoff = Duration::from_millis((attempt as u64) * 200);
                    match cancelable(cancel_rx, tokio::time::sleep(backoff)).await {
                        Some(()) => {}
                        None => {
                            lib.cancel_job(&job_id)?;
                            return Ok(LectureOutcome::Canceled);
                        }
                    }
                }
            }
        }
    }

    let err = last_err.unwrap_or_else(|| Error::Http("watch lecture failed".into()));
    let summary = scrub_text(&err.to_string());
    lib.fail_job(&job_id, &summary)?;
    if let Some(writer) = event_writer {
        let mut ev = Event::new(EventType::LectureFailed, &opts.job_id, "watch");
        ev.artifact_id = artifact_id.to_string();
        ev.error = summary;
        writer.emit(ev)?;
    }
    Ok(LectureOutcome::Failed(err))
}

fn cancellation_requested(rx: &Option<watch::Receiver<bool>>) -> bool {
    rx.as_ref().is_some_and(|rx| *rx.borrow())
}

async fn wait_for_cancel(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// Awaits `future` unless cancellation is signaled first. `None` means canceled.
async fn cancelable<F, T>(rx: &mut Option<watch::Receiver<bool>>, future: F) -> Option<T>
where
    F: Future<Output = T>,
{
    match rx.as_mut() {
        Some(rx) => tokio::select! {
            _ = wait_for_cancel(rx) => None,
            value = future => Some(value),
        },
        None => Some(future.await),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifact::ManifestSelection;
    use crate::library::{ExpectedFile, JobStatus};
    use crate::secrets::SecretString;
    use crate::test_support::private_tempdir as tempdir;
    use bytes::Bytes;
    use http::{Request, Response, StatusCode};
    use http_body_util::Full;
    use hyper::body::Incoming;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use std::convert::Infallible;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    fn respond(status: u16, body: &'static str) -> Response<Full<Bytes>> {
        let mut response = Response::new(Full::new(Bytes::from(body)));
        *response.status_mut() = StatusCode::from_u16(status).unwrap();
        response
    }

    async fn spawn_mock<F, Fut>(handler: F) -> (SocketAddr, JoinHandle<()>)
    where
        F: Fn(Request<Incoming>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response<Full<Bytes>>> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        let server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let handler = handler.clone();
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let service = service_fn(move |req| {
                        let handler = handler.clone();
                        async move { Ok::<_, Infallible>(handler(req).await) }
                    });
                    let _ = http1::Builder::new().serve_connection(io, service).await;
                });
            }
        });
        (addr, server)
    }

    fn watch_config(base_url: String, dir: &Path) -> Config {
        Config {
            base_url,
            token: SecretString::from("tok_watch".to_string()),
            username: "u".into(),
            password: SecretString::from("p".to_string()),
            download_location: dir.join("dl"),
            temp_dir_location: dir.join("temp"),
            api_rate_limit: 20.0,
            enable_jitter: false,
            retry_budget: "0s".into(),
            ..Default::default()
        }
    }

    fn target() -> WatchTarget {
        WatchTarget {
            subject_id: 10,
            session_id: 20,
            label: "CS101".into(),
        }
    }

    #[test]
    fn watch_media_defaults_override_top_level_video() {
        let cfg = Config {
            quality: "720".into(),
            views: "both".into(),
            audio_only: false,
            skip_no_audio: false,
            watch: crate::config::WatchConfig {
                quality: "144".into(),
                views: "left".into(),
                audio_format: "mp3".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let effective = watch_effective_config(&cfg).unwrap();
        assert_eq!(effective.quality, "144");
        assert_eq!(effective.views, "left");
        assert_eq!(effective.audio_format, "mp3");
        assert!(effective.audio_only);
        assert!(effective.skip_no_audio);
        // The caller's top-level video selection is never mutated.
        assert_eq!(cfg.quality, "720");
        assert_eq!(cfg.views, "both");
        assert!(!cfg.audio_only);
    }

    const DRY_RUN_LECTURES: &str = r#"[
        {"ttid":502,"seqNo":2,"topic":"Second","instituteId":1,"subjectId":10,"sessionId":20,"noaudio":0},
        {"ttid":501,"seqNo":1,"topic":"First","instituteId":1,"subjectId":10,"sessionId":20,"noaudio":1}
    ]"#;

    #[tokio::test]
    async fn watch_dry_run_applies_watch_defaults_without_downloading() {
        let (addr, server) = spawn_mock(|req| async move {
            match req.uri().path() {
                "/api/user/profile" => respond(200, "{}"),
                "/api/subjects/10/lectures/20" => respond(200, DRY_RUN_LECTURES),
                _ => respond(404, "404"),
            }
        })
        .await;
        let dir = tempdir().unwrap();
        let cfg = watch_config(format!("http://{addr}/api"), dir.path());
        assert_eq!(cfg.quality, "720");
        assert!(!cfg.skip_no_audio);
        let client = ImpartusClient::from_config(&cfg).unwrap();
        assert!(client.try_cached_login(&cfg).await.unwrap());

        let mut writer = EventWriter::new(Vec::new());
        let cycle = run_watch(
            &cfg,
            &client,
            WatchOptions {
                targets: vec![target()],
                once: true,
                dry_run: true,
                library_path: dir.path().join("library.db"),
                ..Default::default()
            },
            Some(&mut writer),
            None,
        )
        .await
        .unwrap();

        assert!(cycle.dry_run);
        assert!(!cycle.canceled);
        assert_eq!(cycle.listed, 2);
        assert_eq!(cycle.new, 1);
        assert_eq!(cycle.skipped, 1);
        assert_eq!(cycle.downloaded, 0);
        let emitted = String::from_utf8(writer.into_inner().unwrap()).unwrap();
        assert!(emitted.contains("\"job.started\""));
        assert!(emitted.contains("\"job.completed\""));
        server.abort();
    }

    #[tokio::test]
    async fn watch_once_honors_preexisting_cancellation_without_network_work() {
        let dir = tempdir().unwrap();
        let cfg = watch_config("http://127.0.0.1:9/api".into(), dir.path());
        let client = ImpartusClient::from_config(&cfg).unwrap();
        let (tx, rx) = watch::channel(true);
        let mut writer = EventWriter::new(Vec::new());
        let cycle = run_watch(
            &cfg,
            &client,
            WatchOptions {
                targets: vec![target()],
                once: true,
                library_path: dir.path().join("library.db"),
                ..Default::default()
            },
            Some(&mut writer),
            Some(rx),
        )
        .await
        .unwrap();

        assert!(cycle.canceled);
        assert_eq!(cycle.listed, 0);
        let emitted = String::from_utf8(writer.into_inner().unwrap()).unwrap();
        assert!(emitted.contains("\"job.started\""));
        assert!(emitted.contains("\"job.canceled\""));
        drop(tx);
    }

    const CANCEL_LECTURES: &str = r#"[
        {"ttid":501,"seqNo":1,"topic":"Cancel me","instituteId":1,"subjectId":10,"sessionId":20,"noaudio":0}
    ]"#;
    const CANCEL_MASTER: &str =
        "#EXTM3U\n#EXT-X-STREAM-INF:RESOLUTION=1920x144\n/media/144/index.m3u8\n";
    const CANCEL_MEDIA: &str = "#EXTM3U\n#EXTINF:1.0,\n/media/seg1.ts\n#EXT-X-ENDLIST\n";

    #[tokio::test]
    async fn watch_cancel_during_active_download_stops_work_and_cancels_job() {
        let (addr, server) = spawn_mock(|req| async move {
            match req.uri().path() {
                "/api/user/profile" => respond(200, "{}"),
                "/api/subjects/10/lectures/20" => respond(200, CANCEL_LECTURES),
                "/api/fetchvideo" => respond(200, CANCEL_MASTER),
                "/media/144/index.m3u8" => respond(200, CANCEL_MEDIA),
                "/media/seg1.ts" => {
                    std::future::pending::<()>().await;
                    respond(500, "")
                }
                _ => respond(404, "404"),
            }
        })
        .await;
        let dir = tempdir().unwrap();
        let cfg = watch_config(format!("http://{addr}/api"), dir.path());
        let client = ImpartusClient::from_config(&cfg).unwrap();
        assert!(client.try_cached_login(&cfg).await.unwrap());

        let (tx, rx) = watch::channel(false);
        let cancel = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let _ = tx.send(true);
        });
        let library_path = dir.path().join("library.db");
        let mut writer = EventWriter::new(Vec::new());
        let started = std::time::Instant::now();
        let cycle = run_watch(
            &cfg,
            &client,
            WatchOptions {
                targets: vec![target()],
                once: true,
                library_path: library_path.clone(),
                ..Default::default()
            },
            Some(&mut writer),
            Some(rx),
        )
        .await
        .unwrap();
        cancel.await.unwrap();

        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(cycle.canceled);
        assert_eq!(cycle.downloaded, 0);
        assert_eq!(cycle.failed, 0);
        let emitted = String::from_utf8(writer.into_inner().unwrap()).unwrap();
        assert!(emitted.contains("\"job.canceled\""));
        assert!(!emitted.contains("\"lecture.failed\""));

        let lib = Library::open(&library_path).unwrap();
        let jobs = lib.list_jobs().unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].status, JobStatus::Canceled);
        server.abort();
    }

    const RECOVERY_LECTURES: &str = r#"[
        {"ttid":501,"seqNo":1,"topic":"Recovered","instituteId":1,"subjectId":10,"sessionId":20,"noaudio":0}
    ]"#;

    #[tokio::test]
    async fn watch_startup_recovery_completes_published_outputs_before_downloading() {
        let (addr, server) = spawn_mock(|req| async move {
            match req.uri().path() {
                "/api/user/profile" => respond(200, "{}"),
                "/api/subjects/10/lectures/20" => respond(200, RECOVERY_LECTURES),
                _ => respond(404, "404"),
            }
        })
        .await;
        let dir = tempdir().unwrap();
        let library_path = dir.path().join("library.db");
        let output = dir.path().join("recovered.mp3");
        std::fs::write(&output, b"ID3\x04\x00\x00\x00\x00\x00\x00").unwrap();

        let lecture = ManifestLecture {
            ttid: 501,
            institute_id: 1,
            subject_id: 10,
            session_id: 20,
            seq_no: 1,
            topic: "Recovered".into(),
            start_time: String::new(),
            duration_seconds: 60,
            professor: String::new(),
            institute: String::new(),
            no_audio: false,
        };
        let expected = ExpectedArtifact {
            lecture: lecture.clone(),
            selection: ManifestSelection {
                views: "left".into(),
                quality: "144".into(),
                audio_only: true,
                audio_format: "mp3".into(),
            },
            files: vec![ExpectedFile {
                path: output.to_string_lossy().into_owned(),
                role: "audio".into(),
                view: "left".into(),
                container: "mp3".into(),
                sha256: String::new(),
            }],
            produced_at: Utc::now(),
            producer: Producer {
                name: "impartus-cli".into(),
                version: "test".into(),
            },
        };
        let job_id = Uuid::new_v4().to_string();
        {
            let mut lib = Library::open(&library_path).unwrap();
            lib.create_job(&job_id, JobKind::Watch, expected).unwrap();
            lib.start_job(&job_id).unwrap();
        }

        let cfg = watch_config(format!("http://{addr}/api"), dir.path());
        let client = ImpartusClient::from_config(&cfg).unwrap();
        assert!(client.try_cached_login(&cfg).await.unwrap());
        let mut writer = EventWriter::new(Vec::new());
        let cycle = run_watch(
            &cfg,
            &client,
            WatchOptions {
                targets: vec![target()],
                once: true,
                library_path: library_path.clone(),
                ..Default::default()
            },
            Some(&mut writer),
            None,
        )
        .await
        .unwrap();

        assert_eq!(cycle.recovered, vec![job_id.clone()]);
        assert_eq!(cycle.downloaded, 0);
        assert_eq!(cycle.new, 0);
        assert_eq!(cycle.skipped, 1);
        let emitted = String::from_utf8(writer.into_inner().unwrap()).unwrap();
        assert!(emitted.contains("\"lecture.completed\""));
        assert!(emitted.contains("\"recovered\":true"));

        let lib = Library::open(&library_path).unwrap();
        let job = lib.get_job(&job_id).unwrap();
        assert_eq!(job.status, JobStatus::Completed);
        assert!(
            lib.get_manifest(&job.completed_artifact_id)
                .unwrap()
                .is_some()
        );
        server.abort();
    }

    const FAIRNESS_A: &str = r#"[
        {"ttid":501,"seqNo":1,"topic":"Old failure","instituteId":1,"subjectId":10,"sessionId":20,"noaudio":0}
    ]"#;
    const FAIRNESS_B: &str = r#"[
        {"ttid":502,"seqNo":1,"topic":"New lecture","instituteId":1,"subjectId":20,"sessionId":21,"noaudio":0}
    ]"#;

    #[tokio::test]
    async fn watch_fairness_retries_old_failures_behind_never_failed_lectures() {
        let a = Arc::new(AtomicUsize::new(0));
        let b = Arc::new(AtomicUsize::new(0));
        let a_handler = a.clone();
        let b_handler = b.clone();
        let (addr, server) = spawn_mock(move |req| {
            let a = a_handler.clone();
            let b = b_handler.clone();
            async move {
                match req.uri().path() {
                    "/api/user/profile" => respond(200, "{}"),
                    "/api/subjects/10/lectures/20" => respond(200, FAIRNESS_A),
                    "/api/subjects/20/lectures/21" => respond(200, FAIRNESS_B),
                    "/api/fetchvideo" => {
                        let query = req.uri().query().unwrap_or_default();
                        if query.contains("ttid=501") {
                            a.fetch_add(1, Ordering::SeqCst);
                        }
                        if query.contains("ttid=502") {
                            b.fetch_add(1, Ordering::SeqCst);
                        }
                        respond(500, "failed")
                    }
                    _ => respond(404, "404"),
                }
            }
        })
        .await;
        let dir = tempdir().unwrap();
        let cfg = watch_config(format!("http://{addr}/api"), dir.path());
        let client = ImpartusClient::from_config(&cfg).unwrap();
        assert!(client.try_cached_login(&cfg).await.unwrap());
        let library_path = dir.path().join("library.db");
        let targets = vec![
            target(),
            WatchTarget {
                subject_id: 20,
                session_id: 21,
                label: "CS102".into(),
            },
        ];

        let (tx, rx) = watch::channel(false);
        let cancel = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let _ = tx.send(true);
        });
        let cycle = run_watch::<Vec<u8>>(
            &cfg,
            &client,
            WatchOptions {
                targets,
                once: false,
                interval: Duration::from_secs(1),
                max_lectures_per_cycle: 1,
                library_path,
                ..Default::default()
            },
            None,
            Some(rx),
        )
        .await
        .unwrap();
        cancel.await.unwrap();

        assert!(cycle.canceled);
        assert!(cycle.failed >= 1);
        assert_eq!(
            a.load(Ordering::SeqCst),
            1,
            "old failure must not take the next cycle's budget"
        );
        assert_eq!(
            b.load(Ordering::SeqCst),
            1,
            "never-failed lecture got the budget after one failure"
        );
        server.abort();
    }

    const STRICT_MEDIA: &str = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"/media/key\",IV=0x00000000000000000000000000000000\n#EXTINF:1.0,\nhttps://unlisted-cdn.invalid/seg1.ts\n#EXT-X-ENDLIST\n";

    #[tokio::test]
    async fn watch_does_not_retry_strict_media_origin_refusals() {
        let key_fetches = Arc::new(AtomicUsize::new(0));
        let key_handler = key_fetches.clone();
        let (addr, server) = spawn_mock(move |req| {
            let key_fetches = key_handler.clone();
            async move {
                match req.uri().path() {
                    "/api/user/profile" => respond(200, "{}"),
                    "/api/subjects/10/lectures/20" => respond(200, CANCEL_LECTURES),
                    "/api/fetchvideo" => respond(200, CANCEL_MASTER),
                    "/media/144/index.m3u8" => respond(200, STRICT_MEDIA),
                    "/media/key" => {
                        key_fetches.fetch_add(1, Ordering::SeqCst);
                        respond(200, "xx0123456789abcdef")
                    }
                    _ => respond(404, "404"),
                }
            }
        })
        .await;
        let dir = tempdir().unwrap();
        let cfg = Config {
            strict_media_origins: true,
            ..watch_config(format!("http://{addr}/api"), dir.path())
        };
        let client = ImpartusClient::from_config(&cfg).unwrap();
        assert!(client.try_cached_login(&cfg).await.unwrap());
        let library_path = dir.path().join("library.db");
        let mut writer = EventWriter::new(Vec::new());
        let cycle = run_watch(
            &cfg,
            &client,
            WatchOptions {
                targets: vec![target()],
                once: true,
                max_retries: 3,
                library_path: library_path.clone(),
                ..Default::default()
            },
            Some(&mut writer),
            None,
        )
        .await
        .unwrap();

        assert_eq!(cycle.failed, 1);
        assert_eq!(cycle.downloaded, 0);
        assert_eq!(
            key_fetches.load(Ordering::SeqCst),
            1,
            "a strict-origin refusal must end the lecture after one attempt"
        );
        let emitted = String::from_utf8(writer.into_inner().unwrap()).unwrap();
        assert!(emitted.contains("\"lecture.failed\""));
        assert!(emitted.contains("strictMediaOrigins"), "{emitted}");

        let lib = Library::open(&library_path).unwrap();
        let jobs = lib.list_jobs().unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].status, JobStatus::Failed);
        server.abort();
    }
}
