//! Bounded concurrent HLS chunk downloader + in-place AES-CBC decryptor
//! with resumable workspaces, typed progress events for Rune GUI / CLI NDJSON,
//! Go-parity output planning (`LEC 001 ...`), and atomic `.part` FFmpeg publication.

use chrono::{DateTime, Utc};
use futures::stream::{self, StreamExt, TryStreamExt};
use serde::Serialize;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use tokio::fs;
use tokio::process::Command;
use tokio::sync::mpsc;
use url::Url;
use zeroize::Zeroizing;

use crate::artifact::{
    BuildInput, FileSpec, Manifest, ManifestLecture, ManifestSelection, Producer,
};
use crate::client::ImpartusClient;
use crate::config::Config;
use crate::crypto::decrypt_aes_in_place;
use crate::error::{Error, Result};
use crate::library::ExpectedFile;
use crate::models::{Lecture, ParsedPlaylist};
use crate::selection::{AudioFormat, Quality, View};

/// Structured lifecycle events consumable by both a Rune GUI and CLI `--events` NDJSON.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DownloadEvent {
    LectureStarted {
        ttid: i64,
        total_chunks: usize,
    },
    ChunkCompleted {
        ttid: i64,
        completed: usize,
        total: usize,
        bytes: usize,
    },
    MuxingStarted {
        ttid: i64,
    },
    LectureCompleted {
        manifest: Box<Manifest>,
    },
    LectureFailed {
        ttid: i64,
        error: String,
    },
}

/// Planned or materialized output files for a lecture download (matching Go `JoinResult`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JoinResult {
    pub left_output: Option<PathBuf>,
    pub right_output: Option<PathBuf>,
    pub both_output: Option<PathBuf>,
    pub left_container: String,
    pub right_container: String,
    pub both_container: String,
}

impl JoinResult {
    pub fn output_paths(&self) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        if let Some(p) = &self.left_output {
            paths.push(p.clone());
        }
        if let Some(p) = &self.right_output {
            paths.push(p.clone());
        }
        if let Some(p) = &self.both_output {
            paths.push(p.clone());
        }
        paths
    }

    pub fn file_specs(&self, audio_only: bool) -> Result<Vec<FileSpec>> {
        let role = if audio_only { "audio" } else { "video" };
        let mut specs = Vec::new();
        for (opt_path, view, container) in [
            (&self.left_output, "left", &self.left_container),
            (&self.right_output, "right", &self.right_container),
            (&self.both_output, "both", &self.both_container),
        ] {
            if let Some(path) = opt_path {
                specs.push(FileSpec {
                    path: absolute_path(path)?,
                    role: role.to_string(),
                    view: view.to_string(),
                    container: container.clone(),
                    sha256: None,
                    verify_container: true,
                });
            }
        }
        Ok(specs)
    }

    pub fn expected_files(&self, audio_only: bool) -> Result<Vec<ExpectedFile>> {
        let role = if audio_only { "audio" } else { "video" };
        let mut files = Vec::new();
        for (opt_path, view, container) in [
            (&self.left_output, "left", &self.left_container),
            (&self.right_output, "right", &self.right_container),
            (&self.both_output, "both", &self.both_container),
        ] {
            if let Some(path) = opt_path {
                files.push(ExpectedFile {
                    path: absolute_path(path)?.to_string_lossy().into_owned(),
                    role: role.to_string(),
                    view: view.to_string(),
                    container: container.clone(),
                    sha256: String::new(),
                });
            }
        }
        Ok(files)
    }
}

/// Completed high-level lecture download result.
#[derive(Debug, Clone)]
pub struct DownloadLectureResult {
    pub join: JoinResult,
    pub manifest: Manifest,
}

/// Strips path separators and applies final component sanitization matching Go `sanitizeFilename`.
pub fn sanitize_filename(raw: &str) -> String {
    let replaced = raw.replace(['/', '\\', '\0'], "_").trim().to_string();
    let base = Path::new(&replaced)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .trim();
    if base.is_empty() || base == "." || base == ".." {
        "lecture".to_string()
    } else {
        base.to_string()
    }
}

/// Formats the lecture output stem (`LEC 001 <sanitized topic>`).
pub fn lecture_output_base(playlist: &ParsedPlaylist) -> String {
    format!(
        "LEC {:03} {}",
        playlist.seq_no,
        sanitize_filename(&playlist.title)
    )
}

/// Formats a single view output filename (`<base> LEFT VIEW.mp4`, etc.).
pub fn output_filename(base: &str, view: View, container: &str) -> String {
    let suffix = match view {
        View::Left => " LEFT VIEW",
        View::Right => " RIGHT VIEW",
        View::Both => " BOTH",
    };
    format!("{base}{suffix}.{container}")
}

/// Maps an audio format enum to its output file container (Go parity: `aac -> m4a`).
pub fn audio_container(format: AudioFormat) -> &'static str {
    match format {
        AudioFormat::Mp3 => "mp3",
        AudioFormat::M4a | AudioFormat::Aac => "m4a",
        AudioFormat::Opus => "opus",
    }
}

/// Maps an audio format enum to its FFmpeg encoder name.
pub fn audio_codec(format: AudioFormat) -> &'static str {
    match format {
        AudioFormat::Mp3 => "libmp3lame",
        AudioFormat::M4a | AudioFormat::Aac => "aac",
        AudioFormat::Opus => "libopus",
    }
}

/// Maps final output extension to the explicit FFmpeg `-f <muxer>` needed for `.part` temp files.
pub fn ffmpeg_muxer(path: &Path) -> Result<&'static str> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "mp4" => Ok("mp4"),
        "mkv" => Ok("matroska"),
        "mp3" => Ok("mp3"),
        "m4a" => Ok("ipod"),
        "opus" => Ok("opus"),
        _ => Err(Error::InvalidSelection(format!(
            "cannot determine ffmpeg output format for {}",
            path.display()
        ))),
    }
}

/// Rejects leading `-` paths (FFmpeg option injection) and null bytes.
pub fn validate_ffmpeg_path(path: &Path) -> Result<()> {
    let raw = path.to_string_lossy();
    if raw.is_empty() || raw.contains('\0') {
        return Err(Error::InvalidSelection(
            "invalid empty or NUL path for ffmpeg".into(),
        ));
    }
    if raw.starts_with('-') {
        return Err(Error::InvalidSelection(format!(
            "refusing ffmpeg path starting with '-': {raw}"
        )));
    }
    Ok(())
}

/// Ensures `output` stays inside `base_dir` after lexical normalization.
pub fn validate_output_path(base_dir: &Path, output: &Path) -> Result<()> {
    validate_ffmpeg_path(output)?;
    let abs_base = clean_path(&absolute_path(base_dir)?);
    let abs_out = clean_path(&absolute_path(output)?);
    if !abs_out.starts_with(&abs_base) {
        return Err(Error::InvalidSelection(format!(
            "output path {} escapes download directory {}",
            output.display(),
            base_dir.display()
        )));
    }
    Ok(())
}

/// Plans exact final output paths and containers before starting media work (Go `PlanJoinResult`).
pub fn plan_join_result(cfg: &Config, playlist: &ParsedPlaylist) -> Result<JoinResult> {
    if cfg.download_location.as_os_str().is_empty() {
        return Err(Error::InvalidConfig("downloadLocation is required".into()));
    }
    let views = cfg.parsed_view()?;
    let container = if cfg.audio_only {
        audio_container(cfg.parsed_audio_format()?).to_string()
    } else {
        "mp4".to_string()
    };
    let base = lecture_output_base(playlist);
    let mut result = JoinResult::default();

    if views.includes(View::Left) && !playlist.first_view_urls.is_empty() {
        let p = cfg
            .download_location
            .join(output_filename(&base, View::Left, &container));
        validate_output_path(&cfg.download_location, &p)?;
        result.left_output = Some(p);
        result.left_container = container.clone();
    }
    if views.includes(View::Right) && !playlist.second_view_urls.is_empty() {
        let p = cfg
            .download_location
            .join(output_filename(&base, View::Right, &container));
        validate_output_path(&cfg.download_location, &p)?;
        result.right_output = Some(p);
        result.right_container = container.clone();
    }
    if views == View::Both && result.left_output.is_some() && result.right_output.is_some() {
        let both_container = if cfg.audio_only {
            container
        } else {
            "mkv".to_string()
        };
        let p = cfg
            .download_location
            .join(output_filename(&base, View::Both, &both_container));
        validate_output_path(&cfg.download_location, &p)?;
        result.both_output = Some(p);
        result.both_container = both_container;
    }

    if result.output_paths().is_empty() {
        return Err(Error::NoStreams);
    }
    Ok(result)
}

/// One view's chunk set for [`download_view_chunks`].
pub struct ChunkDownload<'a> {
    pub chunk_urls: &'a [String],
    pub aes_key: Option<Arc<Zeroizing<Vec<u8>>>>,
    pub workspace_dir: &'a Path,
    pub prefix: &'a str,
    pub workers: usize,
    pub ttid: i64,
}

/// Downloads and decrypts a view's HLS chunks with bounded concurrency (`workers`).
/// Already-present non-empty chunk files in `workspace_dir` are reused for resume.
pub async fn download_view_chunks(
    client: &ImpartusClient,
    request: ChunkDownload<'_>,
    events: Option<mpsc::Sender<DownloadEvent>>,
) -> Result<Vec<PathBuf>> {
    let ChunkDownload {
        chunk_urls,
        aes_key,
        workspace_dir,
        prefix,
        workers,
        ttid,
    } = request;
    fs::create_dir_all(workspace_dir).await?;
    let concurrency = workers.clamp(1, 12);
    let total = chunk_urls.len();
    let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let indexed: Vec<(usize, String)> = chunk_urls.iter().cloned().enumerate().collect();
    let mut paths: Vec<(usize, PathBuf)> = stream::iter(indexed)
        .map(|(idx, raw_url)| {
            let client = client.clone();
            let ws = workspace_dir.to_path_buf();
            let prefix = prefix.to_string();
            let key = aes_key.clone();
            let completed = completed.clone();
            let events = events.clone();
            async move {
                let target = ws.join(format!("{prefix}_{idx:05}.ts"));
                if let Ok(meta) = fs::metadata(&target).await {
                    if meta.is_file() && meta.len() > 0 {
                        let done = completed.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                        if let Some(tx) = events {
                            let _ = tx
                                .send(DownloadEvent::ChunkCompleted {
                                    ttid,
                                    completed: done,
                                    total,
                                    bytes: meta.len() as usize,
                                })
                                .await;
                        }
                        return Ok::<(usize, PathBuf), Error>((idx, target));
                    }
                }
                let url = Url::parse(&raw_url)?;
                let mut data = client.get_media_bytes(&url).await?;
                if let Some(k) = &key {
                    decrypt_aes_in_place(&mut data, k.as_slice())?;
                }
                let byte_len = data.len();
                let part = ws.join(format!("{prefix}_{idx:05}.{}.part", uuid::Uuid::new_v4()));
                fs::write(&part, &data).await?;
                fs::rename(&part, &target).await?;

                let done = completed.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if let Some(tx) = events {
                    let _ = tx
                        .send(DownloadEvent::ChunkCompleted {
                            ttid,
                            completed: done,
                            total,
                            bytes: byte_len,
                        })
                        .await;
                }
                Ok((idx, target))
            }
        })
        .buffer_unordered(concurrency)
        .try_collect()
        .await?;

    paths.sort_by_key(|(idx, _)| *idx);
    Ok(paths.into_iter().map(|(_, p)| p).collect())
}

/// Writes a local unencrypted M3U8 playlist referencing downloaded chunks using LF line endings
/// and relative filenames when chunks reside in the same directory as `manifest_path`.
pub async fn write_local_m3u8(
    manifest_path: &Path,
    chunks: &[PathBuf],
    durations: &[f64],
) -> Result<()> {
    let manifest_dir = manifest_path.parent();
    let mut content = String::from(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-ALLOW-CACHE:YES\n#EXT-X-TARGETDURATION:11\n#EXT-X-KEY:METHOD=NONE\n",
    );
    for (idx, chunk) in chunks.iter().enumerate() {
        let dur = durations
            .get(idx)
            .copied()
            .filter(|d| *d > 0.0)
            .unwrap_or(1.0);
        content.push_str(&format!("#EXTINF:{dur:.3},\n"));
        let entry = manifest_dir
            .and_then(|dir| chunk.strip_prefix(dir).ok())
            .unwrap_or(chunk.as_path());
        content.push_str(&entry.to_string_lossy());
        content.push('\n');
    }
    content.push_str("#EXT-X-ENDLIST\n");
    fs::write(manifest_path, content).await?;
    Ok(())
}

/// Runs FFmpeg into a same-directory `.part` file using explicit `-f <muxer>`,
/// syncs to disk, and atomically replaces `final_output`.
pub async fn ffmpeg_publish_atomic(
    ffmpeg_bin: Option<&Path>,
    input_m3u8: &Path,
    final_output: &Path,
    extra_args: &[&str],
) -> Result<()> {
    validate_ffmpeg_path(input_m3u8)?;
    validate_ffmpeg_path(final_output)?;
    let mut args: Vec<std::ffi::OsString> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-allowed_extensions".into(),
        "ALL".into(),
        "-i".into(),
        input_m3u8.as_os_str().to_os_string(),
    ];
    args.extend(extra_args.iter().map(std::ffi::OsString::from));
    ffmpeg_publish_atomic_args(ffmpeg_bin, &args, final_output).await
}

/// Merges left and right `.mp4` views into a combined `.mkv` file atomically (`-map 0 -map 1 -c copy`).
pub async fn join_views_atomic(
    ffmpeg_bin: Option<&Path>,
    left_file: &Path,
    right_file: &Path,
    final_mkv: &Path,
) -> Result<()> {
    validate_ffmpeg_path(left_file)?;
    validate_ffmpeg_path(right_file)?;
    validate_ffmpeg_path(final_mkv)?;
    let args: Vec<std::ffi::OsString> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-i".into(),
        left_file.as_os_str().to_os_string(),
        "-i".into(),
        right_file.as_os_str().to_os_string(),
        "-map".into(),
        "0".into(),
        "-map".into(),
        "1".into(),
        "-c".into(),
        "copy".into(),
    ];
    ffmpeg_publish_atomic_args(ffmpeg_bin, &args, final_mkv).await
}

/// Extracts audio from an M3U8 or media file into `final_output` atomically.
pub async fn extract_audio_atomic(
    ffmpeg_bin: Option<&Path>,
    input: &Path,
    final_output: &Path,
    format: AudioFormat,
    is_m3u8: bool,
) -> Result<()> {
    validate_ffmpeg_path(input)?;
    validate_ffmpeg_path(final_output)?;
    let mut args: Vec<std::ffi::OsString> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
    ];
    if is_m3u8 {
        args.push("-allowed_extensions".into());
        args.push("ALL".into());
    }
    args.extend([
        "-i".into(),
        input.as_os_str().to_os_string(),
        "-vn".into(),
        "-acodec".into(),
        audio_codec(format).into(),
        "-ab".into(),
        "192k".into(),
    ]);
    ffmpeg_publish_atomic_args(ffmpeg_bin, &args, final_output).await
}

async fn ffmpeg_publish_atomic_args(
    ffmpeg_bin: Option<&Path>,
    base_args: &[std::ffi::OsString],
    final_output: &Path,
) -> Result<()> {
    let muxer = ffmpeg_muxer(final_output)?;
    let parent = final_output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if parent != Path::new(".") {
        fs::create_dir_all(parent).await?;
    }

    let part_name = format!(
        ".{}.{}.part",
        final_output
            .file_name()
            .unwrap_or_default()
            .to_string_lossy(),
        uuid::Uuid::new_v4()
    );
    let part_path = parent.join(part_name);

    let bin = ffmpeg_bin.unwrap_or_else(|| Path::new("ffmpeg"));
    let output = Command::new(bin)
        .args(base_args)
        .arg("-f")
        .arg(muxer)
        .arg(&part_path)
        .kill_on_drop(true)
        .output()
        .await?;

    if !output.status.success() {
        let _ = fs::remove_file(&part_path).await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::Ffmpeg(stderr.trim().to_string()));
    }

    let file = fs::OpenOptions::new().read(true).open(&part_path).await?;
    file.sync_all().await?;
    drop(file);

    fs::rename(&part_path, final_output).await?;
    Ok(())
}

/// Optional overrides for [`download_lecture`].
pub struct DownloadLectureOptions<'a> {
    pub pre_parsed: Option<&'a ParsedPlaylist>,
    pub ffmpeg_bin: Option<&'a Path>,
    pub producer: Producer,
    pub produced_at: Option<DateTime<Utc>>,
    pub events: Option<mpsc::Sender<DownloadEvent>>,
}

impl Default for DownloadLectureOptions<'_> {
    fn default() -> Self {
        Self {
            pre_parsed: None,
            ffmpeg_bin: None,
            producer: Producer {
                name: "impartus-cli".into(),
                version: env!("CARGO_PKG_VERSION").into(),
            },
            produced_at: None,
            events: None,
        }
    }
}

/// End-to-end lecture download orchestration: fetches playlist (if not provided),
/// downloads & decrypts selected views, muxes atomically via FFmpeg, cleans up
/// temp chunks, and returns a validated `artifact::Manifest`.
pub async fn download_lecture(
    client: &ImpartusClient,
    cfg: &Config,
    lecture: &Lecture,
    opts: DownloadLectureOptions<'_>,
) -> Result<DownloadLectureResult> {
    let DownloadLectureOptions {
        pre_parsed,
        ffmpeg_bin,
        producer,
        produced_at,
        events,
    } = opts;
    let quality: Quality = cfg.parsed_quality()?;
    let views: View = cfg.parsed_view()?;
    let audio_format = if cfg.audio_only {
        Some(cfg.parsed_audio_format()?)
    } else {
        None
    };

    let playlist = match pre_parsed {
        Some(p) => p.clone(),
        None => {
            client
                .fetch_lecture_playlist(lecture, quality, cfg.audio_only)
                .await?
        }
    };
    let plan = plan_join_result(cfg, &playlist)?;
    let total_chunks = if plan.left_output.is_some() {
        playlist.first_view_urls.len()
    } else {
        0
    } + if plan.right_output.is_some() {
        playlist.second_view_urls.len()
    } else {
        0
    };

    if let Some(tx) = &events {
        let _ = tx
            .send(DownloadEvent::LectureStarted {
                ttid: lecture.ttid,
                total_chunks,
            })
            .await;
    }

    let aes_key = match playlist.key_url.as_deref() {
        Some(url) if !url.is_empty() => Some(Arc::new(client.fetch_decryption_key(url).await?)),
        _ => None,
    };

    let ws = cfg
        .temp_dir_location
        .join(format!("lec_{}_{}", lecture.ttid, uuid::Uuid::new_v4()));
    fs::create_dir_all(&ws).await?;
    fs::create_dir_all(&cfg.download_location).await?;

    let run_res: Result<JoinResult> = async {
        let workers = cfg.download_workers_per_lecture.clamp(1, 12);

        if let Some(left_out) = &plan.left_output {
            let left_chunks = download_view_chunks(
                client,
                ChunkDownload {
                    chunk_urls: &playlist.first_view_urls,
                    aes_key: aes_key.clone(),
                    workspace_dir: &ws,
                    prefix: "left",
                    workers,
                    ttid: lecture.ttid,
                },
                events.clone(),
            )
            .await?;
            let left_m3u8 = ws.join("left.m3u8");
            write_local_m3u8(&left_m3u8, &left_chunks, &playlist.first_durations).await?;
            if let Some(tx) = &events {
                let _ = tx
                    .send(DownloadEvent::MuxingStarted { ttid: lecture.ttid })
                    .await;
            }
            if let Some(fmt) = audio_format {
                extract_audio_atomic(ffmpeg_bin, &left_m3u8, left_out, fmt, true).await?;
            } else {
                ffmpeg_publish_atomic(ffmpeg_bin, &left_m3u8, left_out, &["-c", "copy"]).await?;
            }
        }

        if let Some(right_out) = &plan.right_output {
            let right_chunks = download_view_chunks(
                client,
                ChunkDownload {
                    chunk_urls: &playlist.second_view_urls,
                    aes_key: aes_key.clone(),
                    workspace_dir: &ws,
                    prefix: "right",
                    workers,
                    ttid: lecture.ttid,
                },
                events.clone(),
            )
            .await?;
            let right_m3u8 = ws.join("right.m3u8");
            write_local_m3u8(&right_m3u8, &right_chunks, &playlist.second_durations).await?;
            if let Some(tx) = &events {
                let _ = tx
                    .send(DownloadEvent::MuxingStarted { ttid: lecture.ttid })
                    .await;
            }
            if let Some(fmt) = audio_format {
                extract_audio_atomic(ffmpeg_bin, &right_m3u8, right_out, fmt, true).await?;
            } else {
                ffmpeg_publish_atomic(ffmpeg_bin, &right_m3u8, right_out, &["-c", "copy"]).await?;
            }
        }

        if let Some(both_out) = &plan.both_output {
            if let (Some(left_out), Some(right_out)) = (&plan.left_output, &plan.right_output) {
                if let Some(fmt) = audio_format {
                    extract_audio_atomic(ffmpeg_bin, left_out, both_out, fmt, false).await?;
                } else {
                    join_views_atomic(ffmpeg_bin, left_out, right_out, both_out).await?;
                }
            }
        }

        Ok(plan.clone())
    }
    .await;

    let _ = fs::remove_dir_all(&ws).await;

    let join = match run_res {
        Ok(j) => j,
        Err(e) => {
            if let Some(tx) = &events {
                let _ = tx
                    .send(DownloadEvent::LectureFailed {
                        ttid: lecture.ttid,
                        error: e.to_string(),
                    })
                    .await;
            }
            return Err(e);
        }
    };

    let institute_id = if lecture.institute_id > 0 {
        lecture.institute_id
    } else if playlist.institute_id > 0 {
        playlist.institute_id
    } else {
        1
    };

    let manifest = Manifest::build(BuildInput {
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
        files: join.file_specs(cfg.audio_only)?,
        produced_at: produced_at.unwrap_or_else(Utc::now),
        producer,
    })?;

    if let Some(tx) = &events {
        let _ = tx
            .send(DownloadEvent::LectureCompleted {
                manifest: Box::new(manifest.clone()),
            })
            .await;
    }

    Ok(DownloadLectureResult { join, manifest })
}

fn absolute_path(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(clean_path(path))
    } else {
        Ok(clean_path(&std::env::current_dir()?.join(path)))
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn write_local_m3u8_uses_lf_relative_paths_and_durations() {
        let dir = tempdir().unwrap();
        let manifest = dir.path().join("42_first.m3u8");
        let chunks = vec![
            dir.path().join("v0_00000.ts"),
            dir.path().join("v0_00001.ts"),
        ];
        write_local_m3u8(&manifest, &chunks, &[10.5, 9.25])
            .await
            .unwrap();
        let raw = std::fs::read_to_string(&manifest).unwrap();
        assert!(!raw.contains("\r\n"));
        assert!(raw.contains("#EXTINF:10.500,\nv0_00000.ts\n"));
        assert!(raw.contains("#EXTINF:9.250,\nv0_00001.ts\n"));
        assert!(raw.ends_with("#EXT-X-ENDLIST\n"));
    }

    #[test]
    fn sanitize_filename_and_ffmpeg_muxer_match_go_parity() {
        assert_eq!(sanitize_filename("../../evil/topic"), ".._.._evil_topic");
        assert_eq!(sanitize_filename(".."), "lecture");
        assert_eq!(sanitize_filename("  "), "lecture");
        assert_eq!(ffmpeg_muxer(Path::new("a.mp4")).unwrap(), "mp4");
        assert_eq!(ffmpeg_muxer(Path::new("a.mkv")).unwrap(), "matroska");
        assert_eq!(ffmpeg_muxer(Path::new("a.mp3")).unwrap(), "mp3");
        assert_eq!(ffmpeg_muxer(Path::new("a.m4a")).unwrap(), "ipod");
        assert_eq!(ffmpeg_muxer(Path::new("a.opus")).unwrap(), "opus");
        assert!(ffmpeg_muxer(Path::new("a.wav")).is_err());
        assert_eq!(audio_container(AudioFormat::Aac), "m4a");
        assert_eq!(audio_codec(AudioFormat::Mp3), "libmp3lame");
        assert_eq!(audio_codec(AudioFormat::Opus), "libopus");
    }

    #[test]
    fn plan_join_result_matches_go_naming_for_both_views_and_audio_only() {
        let dir = tempdir().unwrap();
        let mut cfg = Config {
            download_location: dir.path().to_path_buf(),
            views: "both".into(),
            ..Default::default()
        };
        let playlist = ParsedPlaylist {
            key_url: None,
            title: "Intro / Algebra".into(),
            first_view_urls: vec!["https://a.example/0.ts".into()],
            second_view_urls: vec!["https://a.example/1.ts".into()],
            first_durations: vec![4.0],
            second_durations: vec![4.0],
            id: 99,
            institute_id: 1,
            subject_id: 10,
            session_id: 20,
            seq_no: 7,
            has_multiple_views: true,
        };
        let plan = plan_join_result(&cfg, &playlist).unwrap();
        assert!(
            plan.left_output
                .unwrap()
                .ends_with("LEC 007 Intro _ Algebra LEFT VIEW.mp4")
        );
        assert!(
            plan.right_output
                .unwrap()
                .ends_with("LEC 007 Intro _ Algebra RIGHT VIEW.mp4")
        );
        assert!(
            plan.both_output
                .unwrap()
                .ends_with("LEC 007 Intro _ Algebra BOTH.mkv")
        );
        assert_eq!(plan.both_container, "mkv");

        cfg.audio_only = true;
        cfg.audio_format = "aac".into();
        let audio_plan = plan_join_result(&cfg, &playlist).unwrap();
        assert_eq!(audio_plan.left_container, "m4a");
        assert_eq!(audio_plan.both_container, "m4a");
    }
}
