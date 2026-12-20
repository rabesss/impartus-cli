//! Loopback decrypting HLS proxy and stream-only playback progress persistence.
//!
//! Serves unencrypted HLS master and per-view playlists on `127.0.0.1:0` behind a
//! random UUID capability token, decrypting Impartus AES-CBC MPEG-TS segments on
//! demand with bounded LRU caching, single-flight deduplication, ahead-of-playhead
//! prefetching, and optional Linux GStreamer MP3 audio transcode fallback.

use bytes::Bytes;
use chrono::{SecondsFormat, Utc};
use http::{HeaderValue, Method, Request, Response, StatusCode, header};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::{Mutex, RwLock, Semaphore, mpsc, watch};
use tokio::task::JoinHandle;
use url::Url;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::client::ImpartusClient;
use crate::crypto::decrypt_aes_in_place;
use crate::error::{Error, Result};
use crate::library::{Library, PlaybackState, prepare_private_state_dir};
use crate::models::ParsedPlaylist;
use crate::selection::{Quality, View};

pub const MAX_SEGMENT_BYTES: usize = 50 * 1024 * 1024;
const MAX_PROXY_CONNECTIONS: usize = 64;
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(5);
const TRANSCODE_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_FFMPEG_STDERR_BYTES: usize = 16 * 1024;
pub const DEFAULT_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;
pub const DEFAULT_CACHE_MAX_SEGMENTS: usize = 64;
pub const DEFAULT_PREFETCH_AHEAD: usize = 2;
pub const DEFAULT_PREFETCH_CONCURRENCY: usize = 2;

/// Controls whether decrypted MPEG-TS audio tracks are served untouched or
/// transcoded to MP3 for Linux GStreamer setups without an AAC decoder plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AudioStreamMode {
    /// Serve decrypted MPEG-TS bytes directly (zero re-encoding; best for `mpv`
    /// and platforms with native AAC decoding).
    Passthrough,
    /// Copy H.264 video and transcode audio to MP3 while preserving TS timestamps.
    TranscodeMp3,
    /// Auto-detect Linux GStreamer AAC decoder support once per process;
    /// falls back to `TranscodeMp3` only when AAC decoding is missing and `ffmpeg` exists.
    #[default]
    AutoGStreamer,
}

impl AudioStreamMode {
    pub fn resolve(self) -> Self {
        match self {
            Self::Passthrough => Self::Passthrough,
            Self::TranscodeMp3 => Self::TranscodeMp3,
            Self::AutoGStreamer => {
                if gstreamer_supports_aac() {
                    Self::Passthrough
                } else if ffmpeg_available() {
                    Self::TranscodeMp3
                } else {
                    Self::Passthrough
                }
            }
        }
    }
}

/// Detects whether the local platform's embedded GStreamer decoder can decode AAC.
pub fn gstreamer_supports_aac() -> bool {
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
    #[cfg(target_os = "linux")]
    {
        static HAS_AAC: LazyLock<bool> = LazyLock::new(|| {
            ["avdec_aac", "faad", "fdkaacdec"].iter().any(|plugin| {
                crate::process::blocking_command("gst-inspect-1.0")
                    .arg(plugin)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false)
            })
        });
        *HAS_AAC
    }
}

fn ffmpeg_available() -> bool {
    static HAS_FFMPEG: LazyLock<bool> = LazyLock::new(|| {
        crate::process::blocking_command("ffmpeg")
            .arg("-version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    });
    *HAS_FFMPEG
}

#[derive(Debug, Clone)]
pub struct StreamOptions {
    pub views: View,
    pub quality: Quality,
    pub audio_mode: AudioStreamMode,
    pub cache_max_bytes: usize,
    pub cache_max_segments: usize,
    pub prefetch_ahead: usize,
    pub prefetch_concurrency: usize,
    pub ffmpeg_bin: Option<PathBuf>,
}

impl Default for StreamOptions {
    fn default() -> Self {
        Self {
            views: View::Both,
            quality: Quality::P720,
            audio_mode: AudioStreamMode::AutoGStreamer,
            cache_max_bytes: DEFAULT_CACHE_MAX_BYTES,
            cache_max_segments: DEFAULT_CACHE_MAX_SEGMENTS,
            prefetch_ahead: DEFAULT_PREFETCH_AHEAD,
            prefetch_concurrency: DEFAULT_PREFETCH_CONCURRENCY,
            ffmpeg_bin: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamFailure {
    Authentication { status: u16 },
    UnconfiguredMediaOrigin { origin: String, status: u16 },
    StrictMediaOriginRefused { origin: String },
}

impl std::fmt::Display for StreamFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Authentication { status } => {
                write!(f, "upstream media authorization failed (status {status})")
            }
            Self::UnconfiguredMediaOrigin { origin, status } => write!(
                f,
                "media origin {origin} is not in mediaOrigins and returned status {status}"
            ),
            Self::StrictMediaOriginRefused { origin } => write!(
                f,
                "media origin {origin} refused by strictMediaOrigins policy"
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum StreamView {
    Left,
    Right,
}

struct KeySlot {
    material: Option<Zeroizing<Vec<u8>>>,
    plain: bool,
    closed: bool,
}

impl KeySlot {
    fn clear() -> Self {
        Self {
            material: None,
            plain: true,
            closed: false,
        }
    }

    fn encrypted(key: Zeroizing<Vec<u8>>) -> Self {
        Self {
            material: Some(key),
            plain: false,
            closed: false,
        }
    }

    fn close(&mut self) {
        self.closed = true;
        self.material = None;
    }
}

#[derive(Clone)]
enum SegmentFetchOutcome {
    Ok(Bytes),
    Err(StatusCode, String),
}

struct LruSegmentCache {
    entries: HashMap<(StreamView, usize), Bytes>,
    order: VecDeque<(StreamView, usize)>,
    total_bytes: usize,
    max_bytes: usize,
    max_segments: usize,
}

impl LruSegmentCache {
    fn new(max_bytes: usize, max_segments: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
            max_bytes,
            max_segments,
        }
    }

    fn get(&mut self, key: (StreamView, usize)) -> Option<Bytes> {
        let value = self.entries.get(&key)?.clone();
        if let Some(pos) = self.order.iter().position(|k| *k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key);
        Some(value)
    }

    fn insert(&mut self, key: (StreamView, usize), value: Bytes) {
        if self.max_bytes == 0 || self.max_segments == 0 || value.len() > self.max_bytes {
            return;
        }
        if let Some(old) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.len());
            if let Some(pos) = self.order.iter().position(|k| *k == key) {
                self.order.remove(pos);
            }
        }
        while (self.total_bytes.saturating_add(value.len()) > self.max_bytes
            || self.entries.len() >= self.max_segments)
            && !self.order.is_empty()
        {
            if let Some(evict_key) = self.order.pop_front()
                && let Some(evicted) = self.entries.remove(&evict_key)
            {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.len());
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(value.len());
        self.entries.insert(key, value);
        self.order.push_back(key);
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.total_bytes = 0;
    }
}

fn shutting_down() -> SegmentFetchOutcome {
    SegmentFetchOutcome::Err(
        StatusCode::SERVICE_UNAVAILABLE,
        "playback is shutting down".into(),
    )
}

type InFlightMap = HashMap<(StreamView, usize), watch::Receiver<Option<SegmentFetchOutcome>>>;

struct ProxyState {
    client: ImpartusClient,
    playlist: ParsedPlaylist,
    expected_host: String,
    port: u16,
    token: String,
    views: View,
    quality: Quality,
    audio_mode: AudioStreamMode,
    ffmpeg_bin: PathBuf,
    key_slot: RwLock<KeySlot>,
    closed: AtomicBool,
    cache: Mutex<LruSegmentCache>,
    in_flight: Mutex<InFlightMap>,
    prefetch_ahead: usize,
    prefetch_sem: Arc<Semaphore>,
    failure_tx: Mutex<Option<mpsc::Sender<StreamFailure>>>,
}

impl ProxyState {
    fn playable_views(&self) -> (bool, bool) {
        let has_left = self.views.includes(View::Left) && !self.playlist.first_view_urls.is_empty();
        let has_right = self.views.includes(View::Right)
            && self.playlist.has_multiple_views
            && !self.playlist.second_view_urls.is_empty();
        (has_left, has_right)
    }

    async fn report_failure(&self, failure: StreamFailure) {
        let tx = { self.failure_tx.lock().await.take() };
        if let Some(sender) = tx {
            let _ = sender.try_send(failure);
        }
    }

    fn view_is_playable(&self, view: StreamView) -> bool {
        let (has_left, has_right) = self.playable_views();
        match view {
            StreamView::Left => has_left,
            StreamView::Right => has_right,
        }
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn view_urls(&self, view: StreamView) -> &[String] {
        match view {
            StreamView::Left => &self.playlist.first_view_urls,
            StreamView::Right => &self.playlist.second_view_urls,
        }
    }

    /// Shares one fetch/decrypt/transcode per segment. The work runs in its own
    /// task, so a request cancelled mid-fetch (mpv closes connections on seek)
    /// never strands the shared entry, and a waiter that sees the producer
    /// vanish retries instead of failing for the rest of the session.
    async fn fetch_segment(self: &Arc<Self>, view: StreamView, idx: usize) -> SegmentFetchOutcome {
        let key = (view, idx);
        for _ in 0..3 {
            if self.is_closed() {
                return shutting_down();
            }
            if let Some(hit) = self.cache.lock().await.get(key) {
                return SegmentFetchOutcome::Ok(hit);
            }

            let mut rx = {
                let mut map = self.in_flight.lock().await;
                match map.get(&key) {
                    Some(rx) => rx.clone(),
                    None => {
                        let (tx, rx) = watch::channel(None);
                        map.insert(key, rx.clone());
                        let state = Arc::clone(self);
                        tokio::spawn(async move {
                            let outcome = state.compute_segment(view, idx).await;
                            if let SegmentFetchOutcome::Ok(bytes) = &outcome {
                                // Shutdown flags closed before it clears the cache, so
                                // checking under the lock keeps decrypted bytes out of it.
                                let mut cache = state.cache.lock().await;
                                if !state.is_closed() {
                                    cache.insert(key, bytes.clone());
                                }
                            }
                            state.in_flight.lock().await.remove(&key);
                            let _ = tx.send(Some(outcome));
                        });
                        rx
                    }
                }
            };

            if rx.wait_for(|v| v.is_some()).await.is_ok()
                && let Some(outcome) = rx.borrow().clone()
            {
                return outcome;
            }
            let mut map = self.in_flight.lock().await;
            if map
                .get(&key)
                .is_some_and(|current| current.same_channel(&rx))
            {
                map.remove(&key);
            }
        }
        SegmentFetchOutcome::Err(StatusCode::BAD_GATEWAY, "segment fetch failed".into())
    }

    async fn compute_segment(&self, view: StreamView, idx: usize) -> SegmentFetchOutcome {
        let Some(raw_url) = self.view_urls(view).get(idx) else {
            return SegmentFetchOutcome::Err(
                StatusCode::NOT_FOUND,
                "segment index out of range".into(),
            );
        };

        // Check key availability before hitting the network if shutting down.
        {
            let slot = self.key_slot.read().await;
            if slot.closed || self.is_closed() {
                return SegmentFetchOutcome::Err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "playback is shutting down".into(),
                );
            }
        }

        let url = match Url::parse(raw_url) {
            Ok(u) => u,
            Err(_) => {
                return SegmentFetchOutcome::Err(
                    StatusCode::BAD_GATEWAY,
                    "invalid upstream segment URL".into(),
                );
            }
        };

        let mut data = match self
            .client
            .get_media_bytes_limited(&url, MAX_SEGMENT_BYTES)
            .await
        {
            Ok(bytes) => bytes,
            Err(Error::Authentication { status, .. }) => {
                self.report_failure(StreamFailure::Authentication { status })
                    .await;
                let code = StatusCode::from_u16(status).unwrap_or(StatusCode::UNAUTHORIZED);
                return SegmentFetchOutcome::Err(code, "upstream authorization failed".into());
            }
            Err(Error::UnconfiguredMediaOrigin { origin, status }) => {
                self.report_failure(StreamFailure::UnconfiguredMediaOrigin { origin, status })
                    .await;
                return SegmentFetchOutcome::Err(
                    StatusCode::BAD_GATEWAY,
                    "unconfigured media origin".into(),
                );
            }
            Err(Error::StrictMediaOriginRefused { origin }) => {
                self.report_failure(StreamFailure::StrictMediaOriginRefused { origin })
                    .await;
                return SegmentFetchOutcome::Err(
                    StatusCode::BAD_GATEWAY,
                    "media origin refused by policy".into(),
                );
            }
            Err(_) => {
                return SegmentFetchOutcome::Err(
                    StatusCode::BAD_GATEWAY,
                    "failed to fetch upstream segment".into(),
                );
            }
        };

        let key_copy: Option<Zeroizing<Vec<u8>>> = {
            let slot = self.key_slot.read().await;
            if slot.closed {
                return SegmentFetchOutcome::Err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "playback is shutting down".into(),
                );
            }
            if slot.plain {
                None
            } else {
                slot.material
                    .as_ref()
                    .map(|k| Zeroizing::new(k.as_slice().to_vec()))
            }
        };

        if let Some(key) = key_copy
            && let Err(e) = decrypt_aes_in_place(&mut data, key.as_slice())
        {
            return SegmentFetchOutcome::Err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to decrypt segment: {e}"),
            );
        }

        if self.audio_mode == AudioStreamMode::TranscodeMp3 {
            match transcode_ts_audio_to_mp3(&self.ffmpeg_bin, data).await {
                Ok(transcoded) => data = transcoded,
                Err(e) => {
                    return SegmentFetchOutcome::Err(
                        StatusCode::BAD_GATEWAY,
                        format!("failed to transcode segment audio: {e}"),
                    );
                }
            }
        }

        SegmentFetchOutcome::Ok(Bytes::from(data))
    }

    fn spawn_prefetch(self: &Arc<Self>, view: StreamView, current_idx: usize) {
        if self.prefetch_ahead == 0 {
            return;
        }
        let total = self.view_urls(view).len();
        let end = (current_idx + self.prefetch_ahead).min(total.saturating_sub(1));
        for next_idx in (current_idx + 1)..=end {
            let state = Arc::clone(self);
            tokio::spawn(async move {
                let Ok(_permit) = state.prefetch_sem.clone().acquire_owned().await else {
                    return;
                };
                if state.is_closed() || state.key_slot.read().await.closed {
                    return;
                }
                if state.cache.lock().await.get((view, next_idx)).is_some() {
                    return;
                }
                let _ = state.fetch_segment(view, next_idx).await;
            });
        }
    }
}

/// Active loopback HLS playback proxy for one lecture.
///
/// Dropping `PlaybackStream` immediately zeroizes the AES decryption key and
/// shuts down the accept loop.
pub struct PlaybackStream {
    pub master_url: String,
    pub left_url: Option<String>,
    pub right_url: Option<String>,
    pub has_left: bool,
    pub has_right: bool,
    pub duration_seconds: f64,
    pub audio_mode: AudioStreamMode,
    failures_rx: mpsc::Receiver<StreamFailure>,
    shutdown_tx: Option<watch::Sender<bool>>,
    state: Arc<ProxyState>,
    accept_task: Option<JoinHandle<()>>,
}

impl PlaybackStream {
    /// Starts a private loopback HLS proxy for `playlist`.
    pub async fn start(
        client: &ImpartusClient,
        playlist: ParsedPlaylist,
        options: StreamOptions,
    ) -> Result<Self> {
        let has_left = options.views.includes(View::Left) && !playlist.first_view_urls.is_empty();
        let has_right = options.views.includes(View::Right)
            && playlist.has_multiple_views
            && !playlist.second_view_urls.is_empty();
        if !has_left && !has_right {
            return Err(Error::NoStreams);
        }

        let key_slot = match playlist.key_url.as_deref() {
            Some(url) if !url.is_empty() => {
                let key = client.fetch_decryption_key(url).await?;
                KeySlot::encrypted(key)
            }
            _ => KeySlot::clear(),
        };

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let expected_host = format!("127.0.0.1:{port}");
        let token = Uuid::new_v4().to_string();
        let resolved_audio = options.audio_mode.resolve();

        let duration_seconds = if has_left {
            playlist.first_durations.iter().copied().sum::<f64>()
        } else {
            playlist.second_durations.iter().copied().sum::<f64>()
        };

        let (failure_tx, failures_rx) = mpsc::channel(1);
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let state = Arc::new(ProxyState {
            client: client.clone(),
            playlist,
            expected_host,
            port,
            token: token.clone(),
            views: options.views,
            quality: options.quality,
            audio_mode: resolved_audio,
            ffmpeg_bin: options
                .ffmpeg_bin
                .unwrap_or_else(|| PathBuf::from("ffmpeg")),
            key_slot: RwLock::new(key_slot),
            closed: AtomicBool::new(false),
            cache: Mutex::new(LruSegmentCache::new(
                options.cache_max_bytes,
                options.cache_max_segments,
            )),
            in_flight: Mutex::new(HashMap::new()),
            prefetch_ahead: options.prefetch_ahead,
            prefetch_sem: Arc::new(Semaphore::new(options.prefetch_concurrency.max(1))),
            failure_tx: Mutex::new(Some(failure_tx)),
        });

        let accept_state = Arc::clone(&state);
        let connections = Arc::new(Semaphore::new(MAX_PROXY_CONNECTIONS));
        let accept_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        let Ok((stream, _peer)) = accepted else {
                            break;
                        };
                        let Ok(permit) = Arc::clone(&connections).try_acquire_owned() else {
                            drop(stream);
                            continue;
                        };
                        let conn_state = Arc::clone(&accept_state);
                        let mut conn_shutdown = shutdown_rx.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            let io = TokioIo::new(stream);
                            let svc = service_fn(move |req: Request<Incoming>| {
                                let st = Arc::clone(&conn_state);
                                async move { Ok::<_, std::convert::Infallible>(handle_request(st, req).await) }
                            });
                            let conn = http1::Builder::new()
                                .timer(TokioTimer::new())
                                .header_read_timeout(HEADER_READ_TIMEOUT)
                                .keep_alive(true)
                                .serve_connection(io, svc);
                            tokio::pin!(conn);
                            tokio::select! {
                                _ = &mut conn => {}
                                _ = conn_shutdown.changed() => {
                                    conn.as_mut().graceful_shutdown();
                                    let _ = tokio::time::timeout(
                                        std::time::Duration::from_millis(250),
                                        conn,
                                    ).await;
                                }
                            }
                        });
                    }
                }
            }
        });

        let master_url = format!("http://127.0.0.1:{port}/{token}/master.m3u8");
        let left_url = has_left.then(|| format!("http://127.0.0.1:{port}/{token}/left.m3u8"));
        let right_url = has_right.then(|| format!("http://127.0.0.1:{port}/{token}/right.m3u8"));

        Ok(Self {
            master_url,
            left_url,
            right_url,
            has_left,
            has_right,
            duration_seconds,
            audio_mode: resolved_audio,
            failures_rx,
            shutdown_tx: Some(shutdown_tx),
            state,
            accept_task: Some(accept_task),
        })
    }

    /// Returns the best single-view playlist URL for `view`, falling back to `master_url`.
    pub fn url_for_view(&self, view: View) -> &str {
        match view {
            View::Left => self.left_url.as_deref().unwrap_or(&self.master_url),
            View::Right => self
                .right_url
                .as_deref()
                .or(self.left_url.as_deref())
                .unwrap_or(&self.master_url),
            View::Both => &self.master_url,
        }
    }

    /// Non-blocking poll for the first critical upstream failure (e.g. 401/403 or media origin).
    pub fn try_recv_failure(&mut self) -> Option<StreamFailure> {
        self.failures_rx.try_recv().ok()
    }

    /// Waits for the first critical upstream failure.
    pub async fn recv_failure(&mut self) -> Option<StreamFailure> {
        self.failures_rx.recv().await
    }

    /// Gracefully stops the proxy and zeroizes the AES decryption key.
    pub async fn shutdown(mut self) {
        self.stop_inner().await;
    }

    async fn stop_inner(&mut self) {
        self.state.closed.store(true, Ordering::Release);
        self.state.key_slot.write().await.close();
        self.state.cache.lock().await.clear();
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(handle) = self.accept_task.take() {
            handle.abort();
            let _ = handle.await;
        }
    }
}

impl Drop for PlaybackStream {
    fn drop(&mut self) {
        self.state.closed.store(true, Ordering::Release);
        if let Ok(mut slot) = self.state.key_slot.try_write() {
            slot.close();
        } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let state = Arc::clone(&self.state);
            handle.spawn(async move { state.key_slot.write().await.close() });
        }
        if let Ok(mut cache) = self.state.cache.try_lock() {
            cache.clear();
        } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let state = Arc::clone(&self.state);
            handle.spawn(async move { state.cache.lock().await.clear() });
        }
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(handle) = self.accept_task.take() {
            handle.abort();
        }
    }
}

async fn handle_request(state: Arc<ProxyState>, req: Request<Incoming>) -> Response<Full<Bytes>> {
    let method = req.method().clone();
    if method != Method::GET && method != Method::HEAD {
        return plain_response(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
    }

    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if host != state.expected_host {
        return plain_response(StatusCode::MISDIRECTED_REQUEST, "unexpected host");
    }

    if req.headers().contains_key(header::ORIGIN) {
        return plain_response(StatusCode::FORBIDDEN, "cross-origin requests forbidden");
    }

    let path = req.uri().path();
    let trimmed = path.strip_prefix('/').unwrap_or(path);
    let mut parts = trimmed.split('/');
    let Some(req_token) = parts.next() else {
        return plain_response(StatusCode::NOT_FOUND, "not found");
    };
    if !constant_time_eq(req_token.as_bytes(), state.token.as_bytes()) {
        return plain_response(StatusCode::NOT_FOUND, "not found");
    }

    let rest: Vec<&str> = parts.collect();
    let is_head = method == Method::HEAD;
    match rest.as_slice() {
        ["master.m3u8"] => serve_master(&state, is_head),
        ["left.m3u8"] => serve_view_playlist(&state, StreamView::Left, is_head),
        ["right.m3u8"] => serve_view_playlist(&state, StreamView::Right, is_head),
        ["segment", view_name, idx_raw] => {
            let view = match *view_name {
                "left" => StreamView::Left,
                "right" => StreamView::Right,
                _ => return plain_response(StatusCode::BAD_REQUEST, "invalid view name"),
            };
            let idx_str = idx_raw.strip_suffix(".ts").unwrap_or(idx_raw);
            let Ok(idx) = idx_str.parse::<usize>() else {
                return plain_response(StatusCode::BAD_REQUEST, "invalid segment index");
            };
            if !state.view_is_playable(view) {
                return plain_response(StatusCode::NOT_FOUND, "view not selected");
            }
            if idx >= state.view_urls(view).len() {
                return plain_response(StatusCode::NOT_FOUND, "segment index out of range");
            }
            match state.fetch_segment(view, idx).await {
                SegmentFetchOutcome::Ok(bytes) => {
                    if !is_head {
                        state.spawn_prefetch(view, idx);
                    }
                    media_response(bytes, "video/MP2T", is_head)
                }
                SegmentFetchOutcome::Err(code, msg) => plain_response(code, &msg),
            }
        }
        _ => plain_response(StatusCode::NOT_FOUND, "not found"),
    }
}

fn serve_master(state: &ProxyState, is_head: bool) -> Response<Full<Bytes>> {
    let (has_left, has_right) = state.playable_views();
    if !has_left && !has_right {
        return plain_response(StatusCode::NOT_FOUND, "no playable views available");
    }
    let (bandwidth, resolution) = hls_variant_metadata(state.quality);
    let mut body = String::from("#EXTM3U\n");
    if has_left {
        body.push_str(&format!(
            "#EXT-X-STREAM-INF:BANDWIDTH={bandwidth},RESOLUTION={resolution},NAME=\"Left View\"\nhttp://127.0.0.1:{}/{}/left.m3u8\n",
            state.port, state.token
        ));
    }
    if has_right {
        body.push_str(&format!(
            "#EXT-X-STREAM-INF:BANDWIDTH={bandwidth},RESOLUTION={resolution},NAME=\"Right View\"\nhttp://127.0.0.1:{}/{}/right.m3u8\n",
            state.port, state.token
        ));
    }
    media_response(Bytes::from(body), "application/vnd.apple.mpegurl", is_head)
}

fn serve_view_playlist(
    state: &ProxyState,
    view: StreamView,
    is_head: bool,
) -> Response<Full<Bytes>> {
    let (has_left, has_right) = state.playable_views();
    let (allowed, urls, durations, view_label) = match view {
        StreamView::Left => (
            has_left,
            &state.playlist.first_view_urls,
            &state.playlist.first_durations,
            "left",
        ),
        StreamView::Right => (
            has_right,
            &state.playlist.second_view_urls,
            &state.playlist.second_durations,
            "right",
        ),
    };
    if !allowed || urls.is_empty() {
        return plain_response(StatusCode::NOT_FOUND, "view unavailable");
    }
    let target_dur = durations
        .iter()
        .copied()
        .filter(|d| d.is_finite() && *d > 0.0)
        .fold(1.0f64, f64::max)
        .ceil() as u64;
    let mut body = format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{target_dur}\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-KEY:METHOD=NONE\n"
    );
    for (idx, _) in urls.iter().enumerate() {
        let dur = durations
            .get(idx)
            .copied()
            .filter(|d| d.is_finite() && *d > 0.0)
            .unwrap_or(1.0);
        body.push_str(&format!(
            "#EXTINF:{dur:.3},\nhttp://127.0.0.1:{}/{}/segment/{view_label}/{idx}.ts\n",
            state.port, state.token
        ));
    }
    body.push_str("#EXT-X-ENDLIST\n");
    media_response(Bytes::from(body), "application/vnd.apple.mpegurl", is_head)
}

fn hls_variant_metadata(quality: Quality) -> (u64, &'static str) {
    match quality {
        Quality::P144 => (300_000, "256x144"),
        Quality::P450 => (900_000, "800x450"),
        Quality::P720 => (2_500_000, "1280x720"),
    }
}

fn media_response(
    bytes: Bytes,
    content_type: &'static str,
    is_head: bool,
) -> Response<Full<Bytes>> {
    let len = bytes.len();
    let body = if is_head { Bytes::new() } else { bytes };
    let mut resp = Response::new(Full::new(body));
    *resp.status_mut() = StatusCode::OK;
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if let Ok(cl) = HeaderValue::from_str(&len.to_string()) {
        h.insert(header::CONTENT_LENGTH, cl);
    }
    add_security_headers(h);
    resp
}

fn plain_response(status: StatusCode, msg: &str) -> Response<Full<Bytes>> {
    let mut body = String::from(msg);
    body.push('\n');
    let mut resp = Response::new(Full::new(Bytes::from(body)));
    *resp.status_mut() = status;
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    add_security_headers(h);
    resp
}

fn add_security_headers(headers: &mut http::HeaderMap) {
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(x ^ y);
    }
    diff == 0
}

async fn transcode_ts_audio_to_mp3(ffmpeg_bin: &Path, input: Vec<u8>) -> Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;

    let mut child = crate::process::command(ffmpeg_bin)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "mpegts",
            "-i",
            "pipe:0",
            "-map",
            "0:v?",
            "-map",
            "0:a?",
            "-c:v",
            "copy",
            "-c:a",
            "libmp3lame",
            "-b:a",
            "128k",
            "-copyts",
            "-muxdelay",
            "0",
            "-muxpreload",
            "0",
            "-f",
            "mpegts",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;

    if let Some(mut stdin) = child.stdin.take() {
        tokio::spawn(async move {
            let _ = stdin.write_all(&input).await;
            let _ = stdin.shutdown().await;
        });
    }

    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::Ffmpeg("ffmpeg stdout unavailable".into()))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| Error::Ffmpeg("ffmpeg stderr unavailable".into()))?;
    let run = async {
        let mut out = Vec::new();
        let mut err = Vec::new();
        // Neither pipe may be left full: ffmpeg would block on it and the
        // other read would never see EOF.
        let read_out = async {
            (&mut stdout)
                .take(MAX_SEGMENT_BYTES as u64 + 1)
                .read_to_end(&mut out)
                .await?;
            if out.len() > MAX_SEGMENT_BYTES {
                let _ = child.start_kill();
            }
            Ok::<_, std::io::Error>(())
        };
        let read_err = async {
            (&mut stderr)
                .take(MAX_FFMPEG_STDERR_BYTES as u64)
                .read_to_end(&mut err)
                .await?;
            tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await
        };
        let (r_out, r_err) = tokio::join!(read_out, read_err);
        r_out?;
        r_err?;
        if out.len() > MAX_SEGMENT_BYTES {
            return Err(Error::Ffmpeg(
                "ffmpeg output exceeds the segment size limit".into(),
            ));
        }
        let status = child.wait().await?;
        Ok::<_, Error>((status, out, err))
    };
    let (status, out, err) = tokio::time::timeout(TRANSCODE_TIMEOUT, run)
        .await
        .map_err(|_| Error::Ffmpeg("ffmpeg transcode timed out".into()))??;
    if !status.success() {
        let stderr = String::from_utf8_lossy(&err);
        return Err(Error::Ffmpeg(stderr.trim().to_string()));
    }
    if out.is_empty() {
        return Err(Error::Ffmpeg("ffmpeg produced empty MPEG-TS output".into()));
    }
    Ok(out)
}

/// Stream-only playback resume checkpoint persisted outside SQLite `library.db`
/// so schema `user_version = 1` remains 100% compatible with the Go binary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamProgressEntry {
    pub ttid: i64,
    pub position_seconds: f64,
    pub duration_seconds: f64,
    pub completed: bool,
    #[serde(default)]
    pub last_view: String,
    #[serde(default)]
    pub last_quality: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StreamProgressFile<T = BTreeMap<i64, StreamProgressEntry>> {
    schema_version: i32,
    entries: T,
}

/// Atomic JSON store for stream-only resume positions keyed by `ttid`.
#[derive(Debug, Clone)]
pub struct StreamProgressStore {
    path: PathBuf,
    entries: BTreeMap<i64, StreamProgressEntry>,
}

impl StreamProgressStore {
    pub fn load(path: PathBuf) -> Result<Self> {
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(Error::InvalidConfig(
                        "stream progress path must not be a symlink or non-regular file".into(),
                    ));
                }
                let raw = fs::read_to_string(&path)?;
                if raw.trim().is_empty() {
                    return Ok(Self {
                        path,
                        entries: BTreeMap::new(),
                    });
                }
                let parsed: StreamProgressFile = serde_json::from_str(&raw)?;
                Ok(Self {
                    path,
                    entries: parsed.entries,
                })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self {
                path,
                entries: BTreeMap::new(),
            }),
            Err(e) => Err(e.into()),
        }
    }

    pub fn get(&self, ttid: i64) -> Option<&StreamProgressEntry> {
        self.entries.get(&ttid)
    }

    pub fn all(&self) -> &BTreeMap<i64, StreamProgressEntry> {
        &self.entries
    }

    /// Updates playback progress for `ttid` (with sticky completion) and atomically saves.
    pub fn upsert(
        &mut self,
        ttid: i64,
        position_seconds: f64,
        duration_seconds: f64,
        completed: bool,
        last_view: View,
        last_quality: Quality,
    ) -> Result<StreamProgressEntry> {
        // Atomic rename protects readers, not writers that loaded an older snapshot.
        // Lock a separate, stable inode and reload before merging this checkpoint.
        let mut lock_path = self.path.clone();
        lock_path.as_mut_os_string().push(".lock");
        let parent = lock_path.parent().filter(|p| !p.as_os_str().is_empty());
        if let Some(parent) = parent {
            prepare_private_state_dir(parent)?;
        }
        if fs::symlink_metadata(&lock_path).is_ok_and(|meta| !meta.is_file()) {
            return Err(Error::InvalidConfig(
                "invalid stream progress lock file".into(),
            ));
        }
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let lock = options.open(lock_path)?;
        if !lock.metadata()?.is_file() {
            return Err(Error::InvalidConfig(
                "invalid stream progress lock file".into(),
            ));
        }
        fs4::fs_std::FileExt::lock_exclusive(&lock)?;
        let mut latest = Self::load(self.path.clone())?;
        let prev_completed = latest.entries.get(&ttid).is_some_and(|e| e.completed);
        let pos = if position_seconds.is_finite() {
            position_seconds.max(0.0)
        } else {
            0.0
        };
        let dur = if duration_seconds.is_finite() {
            duration_seconds.max(0.0)
        } else {
            0.0
        };
        let auto_done = dur > 30.0 && pos >= dur * 0.95;
        let entry = StreamProgressEntry {
            ttid,
            position_seconds: pos,
            duration_seconds: dur,
            completed: prev_completed || completed || auto_done,
            last_view: last_view.as_str().to_string(),
            last_quality: last_quality.as_str().to_string(),
            updated_at: Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
        };
        latest.entries.insert(ttid, entry.clone());
        latest.save()?;
        self.entries = latest.entries;
        Ok(entry)
    }

    fn save(&self) -> Result<()> {
        if let Ok(meta) = fs::symlink_metadata(&self.path)
            && (meta.file_type().is_symlink() || !meta.is_file())
        {
            return Err(Error::InvalidConfig(
                "refusing to write stream progress over symlink or non-regular file".into(),
            ));
        }
        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if parent != Path::new(".") {
            fs::create_dir_all(parent)?;
        }
        let payload = StreamProgressFile {
            schema_version: 1,
            entries: &self.entries,
        };
        let mut bytes = serde_json::to_vec_pretty(&payload)?;
        bytes.push(b'\n');

        let tmp = parent.join(format!(".stream-progress.tmp.{}", Uuid::new_v4()));
        let res: Result<()> = (|| {
            #[cfg(unix)]
            {
                use std::io::Write;
                use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
                let mut f = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&tmp)?;
                f.write_all(&bytes)?;
                f.sync_all()?;
                fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
            }
            #[cfg(not(unix))]
            {
                fs::write(&tmp, &bytes)?;
            }
            fs::rename(&tmp, &self.path)?;
            Ok(())
        })();
        if res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        res
    }

    /// Mirrors a stream progress checkpoint into SQLite `playback` for any
    /// already-downloaded local artifacts matching `entry.ttid`.
    pub fn sync_to_library(lib: &mut Library, entry: &StreamProgressEntry) -> Result<usize> {
        let manifests = lib.find_manifests_by_ttid(entry.ttid)?;
        let mut updated = 0usize;
        for manifest in manifests {
            lib.upsert_playback(&PlaybackState {
                artifact_id: manifest.artifact_id,
                position_seconds: entry.position_seconds,
                duration_seconds: entry.duration_seconds,
                completed: entry.completed,
                last_played_at: entry.updated_at.clone(),
            })?;
            updated += 1;
        }
        Ok(updated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::secrets::SecretString;
    use crate::test_support::private_tempdir as tempdir;
    use aes::cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn encrypt_aes128_zero_iv(plain: &[u8], key: &[u8; 16]) -> Vec<u8> {
        let iv = [0u8; 16];
        let mut out = vec![0u8; plain.len() + 16];
        let len = cbc::Encryptor::<aes::Aes128>::new_from_slices(key, &iv)
            .unwrap()
            .encrypt_padded_b2b_mut::<Pkcs7>(plain, &mut out)
            .unwrap()
            .len();
        out.truncate(len);
        out
    }

    async fn spawn_mock_origin(
        raw_key: Vec<u8>,
        segments: HashMap<String, Vec<u8>>,
        hits: Arc<AtomicUsize>,
    ) -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let raw_key = Arc::new(raw_key);
        let segments = Arc::new(segments);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let rk = Arc::clone(&raw_key);
                let segs = Arc::clone(&segments);
                let hits = Arc::clone(&hits);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let rk = Arc::clone(&rk);
                        let segs = Arc::clone(&segs);
                        let hits = Arc::clone(&hits);
                        async move {
                            let path = req.uri().path().to_string();
                            let resp = if path == "/api/user/profile" {
                                Response::new(Full::new(Bytes::from_static(b"{}")))
                            } else if path == "/key" {
                                Response::new(Full::new(Bytes::from((*rk).clone())))
                            } else if let Some(body) = segs.get(&path) {
                                hits.fetch_add(1, Ordering::SeqCst);
                                Response::new(Full::new(Bytes::from(body.clone())))
                            } else {
                                let mut r = Response::new(Full::new(Bytes::from_static(b"404")));
                                *r.status_mut() = StatusCode::NOT_FOUND;
                                r
                            };
                            Ok::<_, std::convert::Infallible>(resp)
                        }
                    });
                    let _ = http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn loopback_proxy_decrypts_enforces_security_and_caches_segments() {
        let aes_key = [0x42u8; 16];
        let mut raw_key = vec![0xAA, 0xBB];
        raw_key.extend(aes_key.iter().rev().copied());

        let plain0 = b"ts-segment-zero-payload-12345678".to_vec();
        let plain1 = b"ts-segment-one-payload-abcdefgh".to_vec();
        let mut segments = HashMap::new();
        segments.insert("/seg0.ts".into(), encrypt_aes128_zero_iv(&plain0, &aes_key));
        segments.insert("/seg1.ts".into(), encrypt_aes128_zero_iv(&plain1, &aes_key));

        let hits = Arc::new(AtomicUsize::new(0));
        let (base, server_task) = spawn_mock_origin(raw_key, segments, Arc::clone(&hits)).await;

        let cfg = Config {
            base_url: format!("{base}/api"),
            token: SecretString::from("tok_test".to_string()),
            username: "u".into(),
            password: SecretString::from("p".to_string()),
            ..Default::default()
        };
        let client = ImpartusClient::from_config(&cfg).unwrap();
        assert!(client.try_cached_login(&cfg).await.unwrap());

        let playlist = ParsedPlaylist {
            key_url: Some(format!("{base}/key")),
            title: "Test Lecture".into(),
            first_view_urls: vec![format!("{base}/seg0.ts"), format!("{base}/seg1.ts")],
            second_view_urls: vec![format!("{base}/seg1.ts")],
            first_durations: vec![4.0, 4.0],
            second_durations: vec![4.0],
            id: 777,
            institute_id: 1,
            subject_id: 2,
            session_id: 3,
            seq_no: 1,
            has_multiple_views: true,
        };

        let stream = PlaybackStream::start(
            &client,
            playlist,
            StreamOptions {
                views: View::Both,
                quality: Quality::P720,
                audio_mode: AudioStreamMode::Passthrough,
                prefetch_ahead: 0,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        assert!(crate::player::validate_loopback_playback_url(&stream.master_url).is_ok());
        assert!(stream.left_url.is_some());
        assert!(stream.right_url.is_some());

        let http = reqwest::Client::new();

        // Wrong Host -> 421
        let bad_host = http
            .get(&stream.master_url)
            .header("Host", "evil.example:80")
            .send()
            .await
            .unwrap();
        assert_eq!(bad_host.status(), StatusCode::MISDIRECTED_REQUEST);

        // POST -> 405
        let bad_method = http.post(&stream.master_url).send().await.unwrap();

        // Browser Origin header -> 403
        let bad_origin = http
            .get(&stream.master_url)
            .header("Origin", "https://evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(bad_origin.status(), StatusCode::FORBIDDEN);
        assert_eq!(bad_method.status(), StatusCode::METHOD_NOT_ALLOWED);

        // Master playlist lists left and right views
        let master = http.get(&stream.master_url).send().await.unwrap();
        assert_eq!(master.status(), StatusCode::OK);
        assert_eq!(master.headers().get("cache-control").unwrap(), "no-store");
        let master_text = master.text().await.unwrap();
        assert!(master_text.contains("/left.m3u8"));
        assert!(master_text.contains("/right.m3u8"));

        // Left playlist lists decrypted segment URLs
        let left_m3u8 = http
            .get(stream.left_url.as_ref().unwrap())
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let seg0_url = left_m3u8
            .lines()
            .find(|l| l.starts_with("http://"))
            .unwrap()
            .to_string();

        // First fetch hits origin and decrypts; second fetch hits LRU cache.
        let seg0_first = http
            .get(&seg0_url)
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(seg0_first.as_ref(), plain0.as_slice());
        let seg0_second = http
            .get(&seg0_url)
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(seg0_second.as_ref(), plain0.as_slice());
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "second fetch must hit LRU cache"
        );

        // Wrong capability token -> 404
        let bad_tok_url =
            seg0_url.replace(&stream.state.token, "00000000-0000-0000-0000-000000000000");
        let bad_tok = http.get(&bad_tok_url).send().await.unwrap();
        assert_eq!(bad_tok.status(), StatusCode::NOT_FOUND);

        stream.shutdown().await;
        server_task.abort();
    }

    #[test]
    fn stream_progress_store_persists_atomically_with_sticky_completion() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("stream-progress.json");
        let mut store = StreamProgressStore::load(path.clone()).unwrap();
        let mut stale_store = StreamProgressStore::load(path.clone()).unwrap();
        let e1 = store
            .upsert(42, 120.0, 1000.0, false, View::Left, Quality::P720)
            .unwrap();
        assert!(!e1.completed);
        let e2 = store
            .upsert(42, 960.0, 1000.0, false, View::Right, Quality::P720)
            .unwrap();
        assert!(e2.completed, "watching >=95% marks completed");
        stale_store
            .upsert(56, 45.0, 500.0, false, View::Right, Quality::P450)
            .unwrap();
        // A rewind from another process must keep the newer completion and other entry.
        let e3 = stale_store
            .upsert(42, 15.0, 1000.0, false, View::Left, Quality::P450)
            .unwrap();
        assert!(e3.completed);
        assert_eq!(e3.position_seconds, 15.0);

        let reloaded = StreamProgressStore::load(path).unwrap();
        assert_eq!(reloaded.get(56).unwrap().position_seconds, 45.0);
        let saved = reloaded.get(42).unwrap();
        assert!(saved.completed);
        assert_eq!(saved.last_view, "left");
        assert_eq!(saved.last_quality, "450");
    }

    #[tokio::test]
    async fn cancelled_segment_request_does_not_poison_later_requests() {
        let aes_key = [0x24u8; 16];
        let mut raw_key = vec![0xAA, 0xBB];
        raw_key.extend(aes_key.iter().rev().copied());
        let plain = b"slow-segment-payload-0123456789".to_vec();
        let cipher = Arc::new(encrypt_aes128_zero_iv(&plain, &aes_key));
        let raw_key = Arc::new(raw_key);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let origin = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let rk = Arc::clone(&raw_key);
                let body = Arc::clone(&cipher);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let rk = Arc::clone(&rk);
                        let body = Arc::clone(&body);
                        async move {
                            let bytes = match req.uri().path() {
                                "/api/user/profile" => Bytes::from_static(b"{}"),
                                "/key" => Bytes::from((*rk).clone()),
                                _ => {
                                    tokio::time::sleep(Duration::from_millis(300)).await;
                                    Bytes::from((*body).clone())
                                }
                            };
                            Ok::<_, std::convert::Infallible>(Response::new(Full::new(bytes)))
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        let cfg = Config {
            base_url: format!("{base}/api"),
            token: SecretString::from("tok_test".to_string()),
            username: "u".into(),
            password: SecretString::from("p".to_string()),
            ..Default::default()
        };
        let client = ImpartusClient::from_config(&cfg).unwrap();
        assert!(client.try_cached_login(&cfg).await.unwrap());
        let playlist = ParsedPlaylist {
            key_url: Some(format!("{base}/key")),
            title: "Slow".into(),
            first_view_urls: vec![format!("{base}/slow.ts")],
            second_view_urls: vec![],
            first_durations: vec![4.0],
            second_durations: vec![],
            id: 1,
            institute_id: 1,
            subject_id: 1,
            session_id: 1,
            seq_no: 1,
            has_multiple_views: false,
        };
        let stream = PlaybackStream::start(
            &client,
            playlist,
            StreamOptions {
                views: View::Left,
                audio_mode: AudioStreamMode::Passthrough,
                prefetch_ahead: 0,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let state = Arc::clone(&stream.state);
        let first = tokio::time::timeout(
            Duration::from_millis(50),
            state.fetch_segment(StreamView::Left, 0),
        )
        .await;
        assert!(
            first.is_err(),
            "first request should be cancelled mid-fetch"
        );

        match state.fetch_segment(StreamView::Left, 0).await {
            SegmentFetchOutcome::Ok(bytes) => assert_eq!(bytes.as_ref(), plain.as_slice()),
            SegmentFetchOutcome::Err(code, msg) => panic!("segment poisoned: {code} {msg}"),
        }

        stream.shutdown().await;
        assert!(state.cache.lock().await.entries.is_empty());
        assert!(matches!(
            state.fetch_segment(StreamView::Left, 0).await,
            SegmentFetchOutcome::Err(StatusCode::SERVICE_UNAVAILABLE, _)
        ));
        origin.abort();
    }

    #[cfg(unix)]
    fn fake_ffmpeg(dir: &Path, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("ffmpeg");
        std::fs::write(&path, format!("#!/bin/sh\ncat >/dev/null\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn transcode_survives_ffmpeg_stderr_beyond_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let bin = fake_ffmpeg(dir.path(), "head -c 1048576 /dev/zero >&2\nprintf done");
        let out = tokio::time::timeout(
            Duration::from_secs(10),
            transcode_ts_audio_to_mp3(&bin, vec![0u8; 188]),
        )
        .await
        .expect("a chatty ffmpeg must not stall the transcode")
        .unwrap();
        assert_eq!(out, b"done");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn transcode_kills_ffmpeg_that_overflows_stdout() {
        let dir = tempfile::tempdir().unwrap();
        let bin = fake_ffmpeg(dir.path(), "exec cat /dev/zero");
        let err = tokio::time::timeout(
            Duration::from_secs(10),
            transcode_ts_audio_to_mp3(&bin, vec![0u8; 188]),
        )
        .await
        .expect("an endless ffmpeg must be stopped at the size limit")
        .unwrap_err();
        assert!(err.to_string().contains("segment size limit"), "{err}");
    }
}
