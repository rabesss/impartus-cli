//! Bounded concurrent HLS chunk downloader + in-place AES-CBC decryptor
//! with resumable workspaces, typed progress events for Rune GUI / CLI NDJSON,
//! and atomic `.part` FFmpeg publication.

use futures::stream::{self, StreamExt, TryStreamExt};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::fs;
use tokio::process::Command;
use tokio::sync::mpsc;
use url::Url;
use zeroize::Zeroizing;

use crate::artifact::Manifest;
use crate::client::ImpartusClient;
use crate::crypto::decrypt_aes_in_place;
use crate::error::{Error, Result};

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
                if let Some(ref k) = key {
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

/// Runs FFmpeg into a same-directory `.part` file, syncs, and atomically replaces `final_output`.
pub async fn ffmpeg_publish_atomic(
    ffmpeg_bin: Option<&Path>,
    input_m3u8: &Path,
    final_output: &Path,
    extra_args: &[&str],
) -> Result<()> {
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
        .arg("-y")
        .arg("-hide_banner")
        .arg("-allowed_extensions")
        .arg("ALL")
        .arg("-i")
        .arg(input_m3u8)
        .args(extra_args)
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
}
