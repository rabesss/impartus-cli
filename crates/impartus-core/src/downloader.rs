//! Bounded concurrent HLS chunk downloader + in-place AES-CBC decryptor
//! with resumable workspaces, typed progress events for Rune GUI / CLI NDJSON,
//! output planning (`LEC 001 ...`), and atomic `.part` FFmpeg publication.

use chrono::{DateTime, Utc};
use futures::stream::{self, StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs as std_fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::fs;
use tokio::process::Command;
use tokio::sync::mpsc;
use url::Url;
use zeroize::Zeroizing;

use crate::artifact::{
    BuildInput, FileSpec, Identity, Manifest, ManifestLecture, ManifestSelection, Producer,
};
use crate::client::ImpartusClient;
use crate::config::Config;
use crate::crypto::decrypt_aes_in_place;
use crate::error::{Error, Result};
use crate::library::ExpectedFile;
use crate::lockfile::LockFile;
use crate::models::{Lecture, ParsedPlaylist};
use crate::selection::{AudioFormat, Quality, View};

mod workspace_io;
use workspace_io::WorkspaceDir;

/// Fingerprint schema for resumable chunk workspaces. Bump when the
/// provenance fields or chunk naming change.
const RESUME_FORMAT_VERSION: u32 = 1;
const RESUME_META_NAME: &str = "resume.json";
const RESUME_LOCK_NAME: &str = ".lock";
const RESUME_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const MAX_RESUME_META_BYTES: usize = 4 * 1024;
/// Marks chunks copied from a clear (no key) playlist; cannot collide with a
/// lowercase hex SHA-256 key hash.
const CLEAR_KEY_HASH: &str = "clear";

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
        resumed: bool,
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

/// Planned or materialized output files for a lecture download.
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

/// Strips path separators and applies final component sanitization.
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

/// Maps an audio format enum to its output file container (`aac -> m4a`).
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

/// Plans exact final output paths and containers before starting media work.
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
    /// Fsync each finished chunk before publishing it. Required for resumable
    /// workspaces so a crash cannot leave a renamed-but-unflushed chunk that a
    /// later run mistakes for a complete one.
    pub durable: bool,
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
        durable,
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
                let resumed = match fs::symlink_metadata(&target).await {
                    Ok(meta) if meta.is_file() && meta.len() > 0 => Some(meta),
                    _ => None,
                };
                if let Some(meta) = resumed {
                    let done = completed.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    if let Some(tx) = events {
                        let _ = tx
                            .send(DownloadEvent::ChunkCompleted {
                                ttid,
                                completed: done,
                                total,
                                bytes: meta.len() as usize,
                                resumed: true,
                            })
                            .await;
                    }
                    return Ok::<(usize, PathBuf), Error>((idx, target));
                }
                let url = Url::parse(&raw_url)?;
                let mut data = client.get_media_bytes(&url).await?;
                if let Some(k) = &key {
                    decrypt_aes_in_place(&mut data, k.as_slice())?;
                }
                let byte_len = data.len();
                write_chunk_atomically(workspace_dir, &target, &data, durable).await?;

                let done = completed.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if let Some(tx) = events {
                    let _ = tx
                        .send(DownloadEvent::ChunkCompleted {
                            ttid,
                            completed: done,
                            total,
                            bytes: byte_len,
                            resumed: false,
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

/// Writes a decrypted chunk next to `target`, fsyncs when the workspace is
/// resumable, and publishes it with an atomic rename. A final chunk file is
/// therefore only ever visible once complete.
async fn write_chunk_atomically(
    workspace_dir: &Path,
    target: &Path,
    data: &[u8],
    durable: bool,
) -> Result<()> {
    let file_name = target
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let part = workspace_dir.join(format!("{file_name}.{}.part", uuid::Uuid::new_v4()));
    let result = async {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            options.mode(0o600);
        }
        let mut file = options.open(&part).await?;
        use tokio::io::AsyncWriteExt;
        file.write_all(data).await?;
        if durable {
            file.sync_all().await?;
        }
        file.flush().await?;
        drop(file);
        fs::rename(&part, target).await?;
        Ok::<(), Error>(())
    }
    .await;
    if result.is_err() {
        let _ = fs::remove_file(&part).await;
    }
    result
}

/// Writes a local unencrypted M3U8 playlist referencing downloaded chunks using LF line endings
/// and relative filenames when chunks reside in the same directory as `manifest_path`.
pub async fn write_local_m3u8(
    manifest_path: &Path,
    chunks: &[PathBuf],
    durations: &[f64],
) -> Result<()> {
    let manifest_dir = manifest_path.parent();
    let segment_durations: Vec<f64> = (0..chunks.len())
        .map(|idx| {
            durations
                .get(idx)
                .copied()
                .filter(|d| d.is_finite() && *d > 0.0)
                .unwrap_or(1.0)
        })
        .collect();
    let target = segment_durations
        .iter()
        .fold(1.0_f64, |max, d| max.max(*d))
        .ceil() as u64;
    let mut content = format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-ALLOW-CACHE:YES\n#EXT-X-TARGETDURATION:{target}\n#EXT-X-KEY:METHOD=NONE\n",
    );
    for (chunk, dur) in chunks.iter().zip(&segment_durations) {
        content.push_str(&format!("#EXTINF:{dur:.3},\n"));
        let entry = manifest_dir
            .and_then(|dir| chunk.strip_prefix(dir).ok())
            .unwrap_or(chunk.as_path());
        content.push_str(&entry.to_string_lossy());
        content.push('\n');
    }
    content.push_str("#EXT-X-ENDLIST\n");
    if fs::symlink_metadata(manifest_path)
        .await
        .is_ok_and(|meta| !meta.is_file())
    {
        return Err(Error::Io(std::io::Error::other(
            "local playlist path exists and is not a regular file",
        )));
    }
    let dir = manifest_dir
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    write_chunk_atomically(dir, manifest_path, content.as_bytes(), true).await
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

/// Removes a partially published file unless the publication completed.
/// Covers ffmpeg cancellation (the child is killed on drop) and every error
/// between subprocess start and the final rename.
struct PartialOutputGuard {
    path: PathBuf,
    armed: bool,
}

impl PartialOutputGuard {
    fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            armed: true,
        }
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for PartialOutputGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std_fs::remove_file(&self.path);
        }
    }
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
    let partial = PartialOutputGuard::new(&part_path);

    let bin = ffmpeg_bin.unwrap_or_else(|| Path::new("ffmpeg"));
    let output = private_child(bin)
        .args(base_args)
        .arg("-f")
        .arg(muxer)
        .arg(&part_path)
        .kill_on_drop(true)
        .output()
        .await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::Ffmpeg(stderr.trim().to_string()));
    }

    let file = fs::OpenOptions::new().read(true).open(&part_path).await?;
    file.sync_all().await?;
    drop(file);

    fs::rename(&part_path, final_output).await?;
    partial.disarm();
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResumeMeta {
    version: u32,
    fingerprint: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    key_hash: String,
}

fn private_child(bin: &Path) -> Command {
    crate::process::command(bin)
}

struct ResumeState {
    dir: PathBuf,
    ident: std_fs::Metadata,
    meta: ResumeMeta,
}

impl ResumeState {
    fn save(&self) -> Result<()> {
        let data = serde_json::to_vec(&self.meta)?;
        WorkspaceDir::open(&self.dir, &self.ident)?.write_meta(&data)?;
        Ok(())
    }

    /// Discards chunks decrypted with a different key (or clear/encrypted
    /// playlist mode) before any of them are reused. A malformed key fails
    /// without touching the workspace.
    fn verify_key(&mut self, key: Option<&[u8]>) -> Result<()> {
        let key_hash = match key {
            Some(key) => {
                if !matches!(key.len(), 16 | 24 | 32) {
                    return Err(Error::Crypto(format!(
                        "invalid AES key length: {}",
                        key.len()
                    )));
                }
                let mut hasher = Sha256::new();
                hasher.update(b"impartus-resume-key-v1\0");
                hasher.update(key);
                hex_lower(&hasher.finalize())
            }
            None => CLEAR_KEY_HASH.to_string(),
        };
        if self.meta.key_hash == key_hash {
            return Ok(());
        }
        if !self.meta.key_hash.is_empty() {
            clear_workspace_durably(&self.dir, &self.ident, true)?;
        }
        self.meta.key_hash = key_hash;
        self.save()
    }
}

/// Chunk scratch space for one lecture download. A resumable workspace keeps
/// completed chunks after a failure and is removed after success; a one-off
/// workspace (another download owns the resumable directory, or locking is
/// unavailable) is always removed.
struct LectureWorkspace {
    dir: PathBuf,
    lecture_id: i64,
    lock: Option<LockFile>,
    resume: Option<ResumeState>,
    _one_off: Option<workspace_io::OneOff>,
}

impl LectureWorkspace {
    fn is_resumable(&self) -> bool {
        self.resume.is_some()
    }

    fn verify_key(&mut self, key: Option<&[u8]>) -> Result<()> {
        match self.resume.as_mut() {
            Some(resume) => resume.verify_key(key),
            None => Ok(()),
        }
    }

    fn close(self, succeeded: bool) {
        if let (true, Some(lock), Some(resume)) = (succeeded, self.lock, self.resume) {
            discard_workspace(&self.dir, &resume.ident, self.lecture_id, lock);
        }
    }

    fn one_off(dir: PathBuf, lecture_id: i64) -> Result<Self> {
        let cleanup = workspace_io::OneOff::create(&dir)?;
        // Held for the directory's whole life, so the sweep never removes a
        // one-off workspace that a running download still uses.
        let lock = LockFile::try_acquire(&dir.join(RESUME_LOCK_NAME)).ok();
        Ok(Self {
            dir,
            lecture_id,
            lock,
            resume: None,
            _one_off: Some(cleanup),
        })
    }
}

fn write_fingerprint_field(hasher: &mut Sha256, value: &str) {
    hasher.update((value.len() as u64).to_be_bytes());
    hasher.update(value.as_bytes());
}

/// Identifies the chunk set a playlist produces: lecture, selected media
/// selection, key URI, and every segment URI in a length-prefixed encoding.
/// A changed playlist or selection therefore never resumes another run's
/// chunks.
fn resume_fingerprint(
    playlist: &ParsedPlaylist,
    views: View,
    quality: Quality,
    audio_format: Option<AudioFormat>,
) -> String {
    let mut hasher = Sha256::new();
    write_fingerprint_field(
        &mut hasher,
        &format!("impartus-resume-v{RESUME_FORMAT_VERSION}"),
    );
    write_fingerprint_field(&mut hasher, &playlist.id.to_string());
    write_fingerprint_field(&mut hasher, views.as_str());
    write_fingerprint_field(&mut hasher, quality.as_str());
    write_fingerprint_field(
        &mut hasher,
        audio_format.map(AudioFormat::as_str).unwrap_or(""),
    );
    write_fingerprint_field(&mut hasher, playlist.key_url.as_deref().unwrap_or(""));
    for urls in [&playlist.first_view_urls, &playlist.second_view_urls] {
        write_fingerprint_field(&mut hasher, &urls.len().to_string());
        for url in urls {
            write_fingerprint_field(&mut hasher, url);
        }
    }
    hex_lower(&hasher.finalize())
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Opens the stable, selection-scoped resumable workspace for `playlist`.
/// Concurrent downloads of the same lecture fall back to a unique one-off
/// directory instead of sharing or deleting each other's chunks.
fn open_lecture_workspace(
    cfg: &Config,
    playlist: &ParsedPlaylist,
    views: View,
    quality: Quality,
    audio_format: Option<AudioFormat>,
) -> Result<LectureWorkspace> {
    let base = &cfg.temp_dir_location;
    std_fs::create_dir_all(base)?;
    let fingerprint = resume_fingerprint(playlist, views, quality, audio_format);
    // The `.rust-` prefix keeps these apart from workspaces left by older releases.
    let name = format!(
        ".rust-lecture-{}-resume-{}",
        playlist.id,
        &fingerprint[..16]
    );
    sweep_resume_workspaces(base, playlist.id, &fingerprint, &name);
    if let Some(workspace) = try_resume_workspace(&base.join(&name), playlist.id, &fingerprint) {
        return Ok(workspace);
    }
    let dir = base.join(format!(
        ".rust-lecture-{}-once-{}",
        playlist.id,
        uuid::Uuid::new_v4().simple()
    ));
    LectureWorkspace::one_off(dir, playlist.id)
}

fn try_resume_workspace(
    dir: &Path,
    lecture_id: i64,
    fingerprint: &str,
) -> Option<LectureWorkspace> {
    let ident = ensure_private_workspace_dir(dir)?;
    let lock_path = dir.join(RESUME_LOCK_NAME);
    let lock = LockFile::try_acquire(&lock_path).ok()?;
    // The lock may belong to a workspace another process discarded between
    // our open and our lock, or the directory may have been replaced.
    if !lock.holds_path(&lock_path) || !revalidate_workspace(dir, &ident) {
        return None;
    }
    let meta = match read_resume_meta(dir, &ident) {
        Some((meta, _))
            if meta.version == RESUME_FORMAT_VERSION && meta.fingerprint == fingerprint =>
        {
            meta
        }
        _ => {
            clear_workspace_durably(dir, &ident, false).ok()?;
            ResumeMeta {
                version: RESUME_FORMAT_VERSION,
                fingerprint: fingerprint.to_string(),
                key_hash: String::new(),
            }
        }
    };
    let state = ResumeState {
        dir: dir.to_path_buf(),
        ident,
        meta,
    };
    // Also refreshes the workspace mtime used by the TTL sweep.
    state.save().ok()?;
    Some(LectureWorkspace {
        dir: dir.to_path_buf(),
        lecture_id,
        lock: Some(lock),
        resume: Some(state),
        _one_off: None,
    })
}

fn ensure_private_workspace_dir(dir: &Path) -> Option<std_fs::Metadata> {
    match std_fs::symlink_metadata(dir) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                match std_fs::DirBuilder::new().mode(0o700).create(dir) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(_) => return None,
                }
            }
            #[cfg(not(unix))]
            {
                if let Err(err) = std_fs::create_dir(dir) {
                    if err.kind() != std::io::ErrorKind::AlreadyExists {
                        return None;
                    }
                }
            }
        }
        Err(_) => return None,
    }
    let info = std_fs::symlink_metadata(dir).ok()?;
    if info.file_type().is_symlink() || !info.is_dir() || !validate_private_workspace(&info) {
        return None;
    }
    Some(info)
}

#[cfg(unix)]
fn validate_private_workspace(info: &std_fs::Metadata) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    // SAFETY: geteuid has no preconditions and only reads process credentials.
    let euid = unsafe { libc::geteuid() };
    info.permissions().mode() & 0o077 == 0 && info.uid() == euid
}

#[cfg(not(unix))]
fn validate_private_workspace(_info: &std_fs::Metadata) -> bool {
    true
}

#[cfg(unix)]
fn same_workspace(a: &std_fs::Metadata, b: &std_fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev() && a.ino() == b.ino()
}

#[cfg(not(unix))]
fn same_workspace(_a: &std_fs::Metadata, _b: &std_fs::Metadata) -> bool {
    true
}

fn revalidate_workspace(dir: &Path, ident: &std_fs::Metadata) -> bool {
    let Ok(now) = std_fs::symlink_metadata(dir) else {
        return false;
    };
    !now.file_type().is_symlink()
        && now.is_dir()
        && same_workspace(ident, &now)
        && validate_private_workspace(&now)
}

fn read_resume_meta(
    dir: &Path,
    ident: &std_fs::Metadata,
) -> Option<(ResumeMeta, std_fs::Metadata)> {
    let (data, info) = WorkspaceDir::open(dir, ident).ok()?.read_meta().ok()?;
    Some((serde_json::from_slice(&data).ok()?, info))
}

fn clear_workspace_durably(dir: &Path, ident: &std_fs::Metadata, keep_meta: bool) -> Result<()> {
    WorkspaceDir::open(dir, ident)?.clear(true, keep_meta)?;
    Ok(())
}

fn parse_resume_name(name: &str) -> Option<(i64, &str)> {
    let rest = name.strip_prefix(".rust-lecture-")?;
    let (owner, suffix) = rest.split_once("-resume-")?;
    if suffix.len() != 16 || !suffix.bytes().all(is_lower_hex_digit) {
        return None;
    }
    Some((owner.parse().ok()?, suffix))
}

fn parse_one_off_name(name: &str) -> Option<i64> {
    let rest = name.strip_prefix(".rust-lecture-")?;
    let (owner, suffix) = rest.split_once("-once-")?;
    if suffix.len() != 32 || !suffix.bytes().all(is_lower_hex_digit) {
        return None;
    }
    owner.parse().ok()
}

fn is_trash_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(".rust-lecture-") else {
        return false;
    };
    let Some((owner, suffix)) = rest.split_once("-trash-") else {
        return false;
    };
    !owner.is_empty()
        && owner.bytes().all(|b| b.is_ascii_digit())
        && suffix.len() == 16
        && suffix.bytes().all(is_lower_hex_digit)
}

fn is_lower_hex_digit(byte: u8) -> bool {
    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
}

fn workspace_is_removable(
    dir: &Path,
    ident: &std_fs::Metadata,
    owner: i64,
    lecture_id: i64,
    fingerprint: &str,
    now: SystemTime,
) -> bool {
    let Some((meta, info)) = read_resume_meta(dir, ident) else {
        return false;
    };
    let replaced = owner == lecture_id && meta.fingerprint != fingerprint;
    outlived_resume_ttl(&info, now) || replaced
}

fn outlived_resume_ttl(info: &std_fs::Metadata, now: SystemTime) -> bool {
    info.modified()
        .ok()
        .and_then(|modified| now.duration_since(modified).ok())
        .is_some_and(|age| age > RESUME_TTL)
}

/// Removes a one-off workspace that a killed download left behind. Its
/// directory mtime is checked before locking because taking the lock may
/// create the lock file and refresh that mtime; a live download holds this
/// lock for as long as the directory exists.
fn sweep_one_off_workspace(path: &Path, info: &std_fs::Metadata, owner: i64, now: SystemTime) {
    if !outlived_resume_ttl(info, now) {
        return;
    }
    let lock_path = path.join(RESUME_LOCK_NAME);
    let Ok(lock) = LockFile::try_acquire(&lock_path) else {
        return;
    };
    if lock.holds_path(&lock_path) && revalidate_workspace(path, info) {
        discard_workspace(path, info, owner, lock);
    }
}

/// Removes stale or replaced workspaces this lecture no longer uses, stale
/// one-off workspaces, and workspaces a previous run discarded but could not
/// delete. Locked workspaces and workspaces not owned by this user are never
/// touched.
fn sweep_resume_workspaces(base: &Path, lecture_id: i64, fingerprint: &str, current_name: &str) {
    let Ok(entries) = std_fs::read_dir(base) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name == current_name {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let path = entry.path();
        let Ok(info) = std_fs::symlink_metadata(&path) else {
            continue;
        };
        if !validate_private_workspace(&info) {
            continue;
        }
        if is_trash_name(name) {
            if let Ok(workspace) = WorkspaceDir::open(&path, &info) {
                let _ = workspace.remove();
            }
            continue;
        }
        if let Some(owner) = parse_one_off_name(name) {
            sweep_one_off_workspace(&path, &info, owner, now);
            continue;
        }
        let Some((owner, _)) = parse_resume_name(name) else {
            continue;
        };
        if !workspace_is_removable(&path, &info, owner, lecture_id, fingerprint, now) {
            continue;
        }
        let lock_path = path.join(RESUME_LOCK_NAME);
        let Ok(lock) = LockFile::try_acquire(&lock_path) else {
            continue;
        };
        // Recheck under the lock: another download may have moved the
        // workspace away, replaced it, or refreshed it since the first check.
        if !lock.holds_path(&lock_path)
            || !revalidate_workspace(&path, &info)
            || !workspace_is_removable(&path, &info, owner, lecture_id, fingerprint, now)
        {
            continue;
        }
        discard_workspace(&path, &info, owner, lock);
    }
}

/// Renames a locked workspace out of the way before releasing its lock, so a
/// newer download cannot have its fresh workspace deleted, then removes it.
fn discard_workspace(dir: &Path, ident: &std_fs::Metadata, lecture_id: i64, _lock: LockFile) {
    if let Ok(workspace) = WorkspaceDir::open(dir, ident) {
        let _ = workspace.retire(lecture_id);
    }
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
                version: crate::VERSION.into(),
            },
            produced_at: None,
            events: None,
        }
    }
}

/// Resolves the lecture's institute scope from the lecture record or its
/// playlist. A missing scope is an error: fabricating `instituteId=1` would
/// produce a manifest whose canonical artifact identity belongs to another
/// institute. Callers that only know subject/session must resolve the
/// selected course first.
fn resolve_institute_scope(lecture: &Lecture, playlist: &ParsedPlaylist) -> Result<i64> {
    if lecture.institute_id > 0
        && playlist.institute_id > 0
        && lecture.institute_id != playlist.institute_id
    {
        return Err(Error::InvalidSelection(format!(
            "institute scope mismatch for lecture {}: lecture {} vs playlist {}",
            lecture.ttid, lecture.institute_id, playlist.institute_id
        )));
    }
    let institute_id = if lecture.institute_id > 0 {
        lecture.institute_id
    } else {
        playlist.institute_id
    };
    if institute_id <= 0 {
        return Err(Error::InvalidSelection(format!(
            "cannot resolve institute scope for lecture {}: select the lecture through its course",
            lecture.ttid
        )));
    }
    Ok(institute_id)
}

/// End-to-end lecture download orchestration: fetches playlist (if not provided),
/// downloads & decrypts selected views, muxes atomically via FFmpeg, removes the
/// resumable workspace after success (keeping completed chunks on failure so a
/// retry fetches only missing ones), and returns a validated `artifact::Manifest`.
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
    let institute_id = resolve_institute_scope(lecture, &playlist)?;
    // Reject any lecture whose canonical artifact identity is incomplete
    // before fetching keys or chunks, instead of fabricating a scope value.
    let identity = Identity {
        institute_id,
        subject_id: lecture.subject_id,
        session_id: lecture.session_id,
        ttid: lecture.ttid,
        audio_only: cfg.audio_only,
        views,
        quality,
        audio_format,
    };
    identity.artifact_id()?;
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

    fs::create_dir_all(&cfg.download_location).await?;
    let mut workspace = open_lecture_workspace(cfg, &playlist, views, quality, audio_format)?;
    let durable = workspace.is_resumable();
    let ws = workspace.dir.clone();

    let run_res: Result<JoinResult> = async {
        workspace.verify_key(aes_key.as_ref().map(|key| key.as_slice()))?;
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
                    durable,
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
                    durable,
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

        if let (Some(both_out), Some(left_out), Some(right_out)) =
            (&plan.both_output, &plan.left_output, &plan.right_output)
        {
            if let Some(fmt) = audio_format {
                extract_audio_atomic(ffmpeg_bin, left_out, both_out, fmt, false).await?;
            } else {
                join_views_atomic(ffmpeg_bin, left_out, right_out, both_out).await?;
            }
        }

        Ok(plan.clone())
    }
    .await;

    let built: Result<(JoinResult, Manifest)> = async {
        let join = run_res?;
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
        Ok((join, manifest))
    }
    .await;

    let (join, manifest) = match built {
        Ok(built) => {
            workspace.close(true);
            built
        }
        Err(e) => {
            // Validation failures (for example a container mismatch) keep
            // completed chunks so a retry does not re-download them.
            workspace.close(false);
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
        assert!(raw.contains("#EXT-X-TARGETDURATION:11\n"));

        write_local_m3u8(&manifest, &chunks, &[12.2, 4.0])
            .await
            .unwrap();
        let raw = std::fs::read_to_string(&manifest).unwrap();
        assert!(raw.contains("#EXT-X-TARGETDURATION:13\n"), "{raw}");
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

    fn resume_test_playlist(ttid: i64, urls: &[&str]) -> ParsedPlaylist {
        ParsedPlaylist {
            key_url: None,
            title: "Resume Topic".into(),
            first_view_urls: urls.iter().map(|url| (*url).to_string()).collect(),
            second_view_urls: Vec::new(),
            first_durations: vec![1.0; urls.len()],
            second_durations: Vec::new(),
            id: ttid,
            institute_id: 9,
            subject_id: 10,
            session_id: 20,
            seq_no: 1,
            has_multiple_views: false,
        }
    }

    fn resume_test_config(dir: &Path) -> Config {
        Config {
            temp_dir_location: dir.join("temp"),
            ..Default::default()
        }
    }

    #[test]
    fn resume_fingerprint_tracks_playlist_and_selection_scope() {
        let playlist = resume_test_playlist(42, &["https://cdn.example/a.ts"]);
        let base = resume_fingerprint(&playlist, View::Left, Quality::P720, None);
        assert_eq!(base.len(), 64);
        assert!(base.bytes().all(is_lower_hex_digit));
        assert_eq!(
            base,
            resume_fingerprint(&playlist, View::Left, Quality::P720, None)
        );

        let mut changed_url = playlist.clone();
        changed_url.first_view_urls[0] = "https://cdn.example/b.ts".into();
        assert_ne!(
            base,
            resume_fingerprint(&changed_url, View::Left, Quality::P720, None)
        );
        assert_ne!(
            base,
            resume_fingerprint(&playlist, View::Right, Quality::P720, None)
        );
        assert_ne!(
            base,
            resume_fingerprint(&playlist, View::Left, Quality::P144, None)
        );
        assert_ne!(
            base,
            resume_fingerprint(&playlist, View::Left, Quality::P720, Some(AudioFormat::Mp3))
        );

        let mut keyed = playlist.clone();
        keyed.key_url = Some("https://cdn.example/key".into());
        assert_ne!(
            base,
            resume_fingerprint(&keyed, View::Left, Quality::P720, None)
        );
    }

    #[test]
    fn failed_workspace_keeps_resume_state_and_success_discards_it() {
        let dir = tempdir().unwrap();
        let cfg = resume_test_config(dir.path());
        let playlist = resume_test_playlist(42, &["https://cdn.example/a.ts"]);

        let workspace =
            open_lecture_workspace(&cfg, &playlist, View::Left, Quality::P720, None).unwrap();
        assert!(workspace.is_resumable());
        let workspace_dir = workspace.dir.clone();
        let name = workspace_dir.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with(".rust-lecture-42-resume-"));
        std::fs::write(workspace_dir.join("left_00000.ts"), b"chunk").unwrap();
        workspace.close(false);

        assert!(workspace_dir.join("left_00000.ts").exists());
        assert!(workspace_dir.join(RESUME_META_NAME).exists());

        let resumed =
            open_lecture_workspace(&cfg, &playlist, View::Left, Quality::P720, None).unwrap();
        assert_eq!(resumed.dir, workspace_dir);
        assert!(resumed.is_resumable());
        resumed.close(true);
        assert!(!workspace_dir.exists());
    }

    #[test]
    fn concurrent_owner_falls_back_to_one_off_workspace() {
        let dir = tempdir().unwrap();
        let cfg = resume_test_config(dir.path());
        let playlist = resume_test_playlist(42, &["https://cdn.example/a.ts"]);

        let first =
            open_lecture_workspace(&cfg, &playlist, View::Left, Quality::P720, None).unwrap();
        let second =
            open_lecture_workspace(&cfg, &playlist, View::Left, Quality::P720, None).unwrap();
        assert!(first.is_resumable());
        assert!(!second.is_resumable());
        assert_ne!(first.dir, second.dir);
        assert!(
            second
                .dir
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .contains("-once-")
        );
        let second_dir = second.dir.clone();
        second.close(false);
        assert!(!second_dir.exists());

        first.close(true);
    }

    #[test]
    fn changed_key_or_clear_marker_discards_resumed_chunks() {
        let dir = tempdir().unwrap();
        let cfg = resume_test_config(dir.path());
        let playlist = resume_test_playlist(42, &["https://cdn.example/a.ts"]);
        let mut workspace =
            open_lecture_workspace(&cfg, &playlist, View::Left, Quality::P720, None).unwrap();
        let chunk = workspace.dir.join("left_00000.ts");
        std::fs::write(&chunk, b"chunk").unwrap();

        workspace.verify_key(Some(&[1u8; 16])).unwrap();
        assert!(chunk.exists());
        workspace.verify_key(Some(&[1u8; 16])).unwrap();
        assert!(chunk.exists());

        workspace.verify_key(Some(&[2u8; 16])).unwrap();
        assert!(!chunk.exists());

        std::fs::write(&chunk, b"chunk").unwrap();
        workspace.verify_key(None).unwrap();
        assert!(!chunk.exists());

        std::fs::write(&chunk, b"chunk").unwrap();
        workspace.verify_key(Some(&[3u8; 12])).unwrap_err();
        assert!(chunk.exists(), "malformed key must not discard chunks");

        workspace.close(false);
    }

    #[test]
    fn changed_playlist_sweeps_the_stale_workspace() {
        let dir = tempdir().unwrap();
        let cfg = resume_test_config(dir.path());
        let playlist_a = resume_test_playlist(42, &["https://cdn.example/a.ts"]);
        let playlist_b = resume_test_playlist(42, &["https://cdn.example/b.ts"]);

        let stale =
            open_lecture_workspace(&cfg, &playlist_a, View::Left, Quality::P720, None).unwrap();
        let stale_dir = stale.dir.clone();
        std::fs::write(stale_dir.join("left_00000.ts"), b"chunk").unwrap();
        stale.close(false);

        let fresh =
            open_lecture_workspace(&cfg, &playlist_b, View::Left, Quality::P720, None).unwrap();
        assert_ne!(fresh.dir, stale_dir);
        assert!(!stale_dir.exists(), "stale playlist workspace was reused");
        fresh.close(true);
    }

    #[cfg(unix)]
    fn backdate(path: &Path, age: Duration) {
        std::fs::File::open(path)
            .unwrap()
            .set_modified(SystemTime::now() - age)
            .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn sweep_removes_stale_one_off_workspaces_left_by_a_killed_download() {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

        let dir = tempdir().unwrap();
        let cfg = resume_test_config(dir.path());
        let base = cfg.temp_dir_location.clone();
        std::fs::create_dir_all(&base).unwrap();
        let once_name =
            |id: i64| format!(".rust-lecture-{id}-once-{}", uuid::Uuid::new_v4().simple());
        let scratch = |name: &str, mode: u32| {
            let path = base.join(name);
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .unwrap();
            std::fs::write(path.join("left_00000.ts"), b"chunk").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            path
        };
        let old = RESUME_TTL + Duration::from_secs(60);

        let killed = scratch(&once_name(7), 0o700);
        backdate(&killed, old);
        let recent = scratch(&once_name(7), 0o700);
        let shared = scratch(&once_name(7), 0o755);
        backdate(&shared, old);
        let unrecognized = scratch(".rust-lecture-7-once-not-a-uuid", 0o700);
        backdate(&unrecognized, old);
        let running = LectureWorkspace::one_off(base.join(once_name(8)), 8).unwrap();
        let running_dir = running.dir.clone();
        std::fs::write(running_dir.join("left_00000.ts"), b"chunk").unwrap();
        backdate(&running_dir, old);

        let playlist = resume_test_playlist(42, &["https://cdn.example/a.ts"]);
        let workspace =
            open_lecture_workspace(&cfg, &playlist, View::Left, Quality::P720, None).unwrap();

        assert!(!killed.exists(), "stale one-off workspace was kept");
        assert!(recent.exists(), "recent one-off workspace was removed");
        assert!(shared.exists(), "non-private workspace was removed");
        assert!(unrecognized.exists(), "unrecognized directory was removed");
        assert!(running_dir.exists(), "one-off workspace in use was removed");
        let trash = std::fs::read_dir(&base)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains("-trash-"))
            .count();
        assert_eq!(trash, 0);

        workspace.close(true);
        drop(running);
        assert!(!running_dir.exists());
    }

    #[cfg(unix)]
    fn part_files(dir: &Path) -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("part"))
            .collect();
        files.sort();
        files
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ffmpeg_failure_and_cancellation_leave_no_part_files() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let input = dir.path().join("input.m3u8");
        let output = dir.path().join("lecture.mp4");
        std::fs::write(&input, b"#EXTM3U\n").unwrap();

        let failing = dir.path().join("ffmpeg-fail.sh");
        std::fs::write(
            &failing,
            "#!/bin/sh\nfor last; do :; done\nprintf 'partial' > \"$last\"\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&failing, std::fs::Permissions::from_mode(0o755)).unwrap();

        let err = ffmpeg_publish_atomic(Some(&failing), &input, &output, &[])
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Ffmpeg(_)));
        assert!(!output.exists());
        assert!(part_files(dir.path()).is_empty());

        let hanging = dir.path().join("ffmpeg-hang.sh");
        std::fs::write(
            &hanging,
            "#!/bin/sh\nfor last; do :; done\nprintf 'partial' > \"$last\"\nexec sleep 5\n",
        )
        .unwrap();
        std::fs::set_permissions(&hanging, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut pending = Box::pin(ffmpeg_publish_atomic(Some(&hanging), &input, &output, &[]));
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
            result = &mut pending => panic!("hanging ffmpeg finished early: {result:?}"),
        }
        assert_eq!(
            part_files(dir.path()).len(),
            1,
            "hanging ffmpeg should have written its part file"
        );
        drop(pending);
        assert!(!output.exists());
        assert!(part_files(dir.path()).is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_playlist_is_private_and_refuses_symlink_targets() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let manifest = dir.path().join("1_first.m3u8");
        let chunk = dir.path().join("first_00000.ts");
        write_local_m3u8(&manifest, std::slice::from_ref(&chunk), &[2.0])
            .await
            .unwrap();
        let mode = std::fs::metadata(&manifest).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let decoy = dir.path().join("decoy");
        std::fs::write(&decoy, b"keep").unwrap();
        let linked = dir.path().join("2_first.m3u8");
        std::os::unix::fs::symlink(&decoy, &linked).unwrap();
        assert!(write_local_m3u8(&linked, &[chunk], &[2.0]).await.is_err());
        assert_eq!(std::fs::read(&decoy).unwrap(), b"keep");
    }
}
