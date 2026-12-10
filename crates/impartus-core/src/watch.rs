//! Durable lecture polling watcher matching `internal/watch/watch.go`.
//!
//! Coordinates exclusive execution via `lockfile::LockFile`, recovers interrupted
//! `running` jobs on startup, skips verified existing artifacts unless `--force`,
//! bounds per-cycle downloads, and emits v1 NDJSON events when configured.

use chrono::Utc;
use serde::Serialize;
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
use crate::library::{ExpectedArtifact, JobKind, Library, VerifyOptions};
use crate::lockfile::LockFile;
use crate::models::Lecture;
use crate::selection::{Quality, View};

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
                version: env!("CARGO_PKG_VERSION").into(),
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
pub async fn run_watch(
    cfg: &Config,
    client: &ImpartusClient,
    mut opts: WatchOptions,
    mut event_writer: Option<&mut EventWriter<Vec<u8>>>,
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
    if opts.job_id.trim().is_empty() {
        opts.job_id = Uuid::new_v4().to_string();
    }
    let once = opts.once || opts.dry_run || opts.force;
    let lock_path = opts
        .library_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("watch.lock");
    let _lock = LockFile::try_acquire(&lock_path)?;
    let mut lib = Library::open(&opts.library_path)?;

    let mut recovered = Vec::new();
    if !opts.dry_run {
        let _ = lib.mark_running_jobs_recoverable()?;
        for job in lib.list_recoverable_jobs(Some(JobKind::Watch))? {
            recovered.push(job.id);
        }
    }

    if let Some(writer) = event_writer.as_deref_mut() {
        let mut ev = Event::new(EventType::JobStarted, &opts.job_id, "watch");
        ev.status = "running".into();
        writer.emit(ev)?;
    }

    let latest = loop {
        let mut cycle =
            run_watch_cycle(cfg, client, &mut lib, &opts, event_writer.as_deref_mut()).await?;
        cycle.recovered = recovered.clone();
        if once {
            break cycle;
        }
        let interval = opts.interval.max(Duration::from_secs(1));
        match cancel_rx.as_mut() {
            Some(rx) => {
                tokio::select! {
                    _ = tokio::time::sleep(interval) => {}
                    changed = rx.changed() => {
                        if changed.is_err() || *rx.borrow() {
                            if let Some(writer) = event_writer.as_deref_mut() {
                                let _ = writer.emit(Event::cancellation(&opts.job_id, "watch", "watch canceled", Utc::now()));
                            }
                            return Ok(cycle);
                        }
                    }
                }
            }
            None => tokio::time::sleep(interval).await,
        }
    };

    if let Some(writer) = event_writer {
        if latest.failed > 0 {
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
pub async fn run_watch_cycle(
    cfg: &Config,
    client: &ImpartusClient,
    lib: &mut Library,
    opts: &WatchOptions,
    mut event_writer: Option<&mut EventWriter<Vec<u8>>>,
) -> Result<CycleResult> {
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
    let mut processed_this_cycle = 0usize;

    for target in &opts.targets {
        let mut lectures = client
            .get_lectures(target.subject_id, target.session_id)
            .await?;
        // Chronological order (oldest first), matching Go watch.
        lectures.reverse();
        result.listed += lectures.len();

        for lecture in lectures {
            if cfg.skip_no_audio && lecture.no_audio == 1 {
                result.skipped += 1;
                continue;
            }
            let institute_id = if lecture.institute_id > 0 {
                lecture.institute_id
            } else {
                1
            };
            let id = Identity {
                institute_id,
                subject_id: lecture.subject_id,
                session_id: lecture.session_id,
                ttid: lecture.ttid,
                audio_only: cfg.audio_only,
                views,
                quality,
                audio_format,
            };
            let artifact_id = id.artifact_id()?;

            if !opts.force && is_verified_in_library(lib, &artifact_id)? {
                result.skipped += 1;
                continue;
            }

            result.new += 1;
            if processed_this_cycle >= budget {
                result.skipped += 1;
                continue;
            }
            processed_this_cycle += 1;

            if opts.dry_run {
                continue;
            }

            let lecture_outcome = process_watch_lecture(
                cfg,
                client,
                lib,
                opts,
                target,
                &lecture,
                &artifact_id,
                event_writer.as_deref_mut(),
            )
            .await;

            match lecture_outcome {
                Ok(manifest) => {
                    for f in &manifest.files {
                        result.outputs.push(f.path.clone());
                    }
                    result.artifacts.push(manifest);
                    result.downloaded += 1;
                }
                Err(e) => {
                    result.failed += 1;
                    result.errors.push(scrub_text(&e.to_string()));
                }
            }
        }
    }

    Ok(result)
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

#[allow(clippy::too_many_arguments)]
async fn process_watch_lecture(
    cfg: &Config,
    client: &ImpartusClient,
    lib: &mut Library,
    opts: &WatchOptions,
    target: &WatchTarget,
    lecture: &Lecture,
    artifact_id: &str,
    mut event_writer: Option<&mut EventWriter<Vec<u8>>>,
) -> Result<Manifest> {
    let quality: Quality = cfg.parsed_quality()?;
    let views: View = cfg.parsed_view()?;
    let audio_format = if cfg.audio_only {
        Some(cfg.parsed_audio_format()?)
    } else {
        None
    };

    let playlist = client
        .fetch_lecture_playlist(lecture, quality, cfg.audio_only)
        .await?;
    let plan = plan_join_result(cfg, &playlist)?;
    let institute_id = if lecture.institute_id > 0 {
        lecture.institute_id
    } else if playlist.institute_id > 0 {
        playlist.institute_id
    } else {
        1
    };

    let job_uuid = Uuid::new_v4().to_string();
    let produced_at = Utc::now();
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
        files: plan.expected_files(cfg.audio_only)?,
        produced_at,
        producer: opts.producer.clone(),
    };

    lib.create_job(&job_uuid, JobKind::Watch, expected)?;
    lib.start_job(&job_uuid)?;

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
        writer.emit(ev)?;
    }

    let max_attempts = opts.max_retries.max(1);
    let mut last_err = None;
    for attempt in 1..=max_attempts {
        match download_lecture(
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
        )
        .await
        {
            Ok(done) => {
                lib.complete_job_with_manifest(&job_uuid, &done.manifest)?;
                if let Some(writer) = event_writer.as_deref_mut() {
                    let mut ev = Event::new(EventType::LectureCompleted, &opts.job_id, "watch");
                    ev.artifact_id = done.manifest.artifact_id.clone();
                    ev.artifact = Some(done.manifest.clone());
                    ev.outputs = done.manifest.files.iter().map(|f| f.path.clone()).collect();
                    writer.emit(ev)?;
                }
                return Ok(done.manifest);
            }
            Err(e) => {
                last_err = Some(e);
                if attempt < max_attempts {
                    tokio::time::sleep(Duration::from_millis((attempt as u64) * 200)).await;
                }
            }
        }
    }

    let err = last_err.unwrap_or_else(|| Error::Http("watch lecture failed".into()));
    let summary = scrub_text(&err.to_string());
    let _ = lib.fail_job(&job_uuid, &summary);
    if let Some(writer) = event_writer {
        let mut ev = Event::new(EventType::LectureFailed, &opts.job_id, "watch");
        ev.artifact_id = artifact_id.to_string();
        ev.error = summary;
        writer.emit(ev)?;
    }
    Err(err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::SecretString;
    use bytes::Bytes;
    use http::{Request, Response, StatusCode};
    use http_body_util::Full;
    use hyper::body::Incoming;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use tempfile::tempdir;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn watch_dry_run_lists_and_counts_new_lectures_without_downloading() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let lectures_json = serde_json::json!([
            {
                "ttid": 502,
                "seqNo": 2,
                "topic": "Second",
                "instituteId": 1,
                "subjectId": 10,
                "sessionId": 20,
                "noaudio": 0
            },
            {
                "ttid": 501,
                "seqNo": 1,
                "topic": "First",
                "instituteId": 1,
                "subjectId": 10,
                "sessionId": 20,
                "noaudio": 1
            }
        ])
        .to_string();

        let srv = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let body = lectures_json.clone();
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let body = body.clone();
                        async move {
                            let resp = match req.uri().path() {
                                "/api/user/profile" => {
                                    Response::new(Full::new(Bytes::from_static(b"{}")))
                                }
                                "/api/subjects/10/lectures/20" => {
                                    Response::new(Full::new(Bytes::from(body)))
                                }
                                _ => {
                                    let mut r =
                                        Response::new(Full::new(Bytes::from_static(b"404")));
                                    *r.status_mut() = StatusCode::NOT_FOUND;
                                    r
                                }
                            };
                            Ok::<_, std::convert::Infallible>(resp)
                        }
                    });
                    let _ = http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        let dir = tempdir().unwrap();
        let cfg = Config {
            base_url: format!("http://{addr}/api"),
            token: SecretString::from("tok_watch".to_string()),
            username: "u".into(),
            password: SecretString::from("p".to_string()),
            skip_no_audio: true,
            download_location: dir.path().join("dl"),
            ..Default::default()
        };

        let client = ImpartusClient::from_config(&cfg).unwrap();
        assert!(client.try_cached_login(&cfg).await.unwrap());

        let mut writer = EventWriter::new(Vec::new());
        let cycle = run_watch(
            &cfg,
            &client,
            WatchOptions {
                targets: vec![WatchTarget {
                    subject_id: 10,
                    session_id: 20,
                    label: "CS101".into(),
                }],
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
        assert_eq!(cycle.listed, 2);
        assert_eq!(cycle.new, 1);
        assert_eq!(cycle.skipped, 1);
        assert_eq!(cycle.downloaded, 0);
        let emitted = String::from_utf8(writer.into_inner().unwrap()).unwrap();
        assert!(emitted.contains("\"job.started\""));
        assert!(emitted.contains("\"job.completed\""));
        srv.abort();
    }
}
