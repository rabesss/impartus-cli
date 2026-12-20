//! Async Tokio backend bridge for the native Rune streaming GUI.
//!
//! Keeps all network I/O, AES-CBC decryption, loopback HLS serving, SQLite library
//! queries, and background FFmpeg downloads completely off the Rune UI thread,
//! waking the UI via `rune::Waker` only when state changes arrive.

#![forbid(unsafe_code)]

use impartus_core::artifact::{Manifest, Producer};
use impartus_core::client::ImpartusClient;
use impartus_core::config::{
    Config, default_library_path, default_stream_progress_path, resolve_default_config_path,
};
use impartus_core::downloader::{DownloadEvent, DownloadLectureOptions, download_lecture};
use impartus_core::events::scrub_text;
use impartus_core::library::Library;
use impartus_core::models::{Course, Lecture};
use impartus_core::secrets::{ExposeSecret, SecretString};
use impartus_core::selection::{Quality, View};
use impartus_core::stream::{
    AudioStreamMode, PlaybackStream, StreamOptions, StreamProgressEntry, StreamProgressStore,
};
use rune::Waker;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, mpsc};
use tokio::runtime::Runtime;
use tokio::sync::mpsc as tokio_mpsc;

pub struct ReadyStream {
    pub request_id: u64,
    pub lecture: Lecture,
    pub master_url: String,
    pub left_url: Option<String>,
    pub right_url: Option<String>,
    pub has_left: bool,
    pub has_right: bool,
    pub duration_seconds: f64,
    pub quality: Quality,
    pub audio_mode: AudioStreamMode,
    pub resume_seconds: Option<f64>,
    pub handle: PlaybackStream,
}

/// Origin of an authentication result so the UI can drop stale responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthRequest {
    /// Automatic startup attempt using saved credentials or a cached token.
    Boot,
    /// Explicit sign-in submitted by the user, correlated by attempt id.
    SignIn(u64),
    /// Course-catalog refresh for the already-live session.
    Refresh(u64),
}

pub enum BackendEvent {
    BootReady {
        config_path: PathBuf,
        base_url: String,
        username: String,
        has_credentials: bool,
        config_error: Option<String>,
        progress: BTreeMap<i64, StreamProgressEntry>,
        library_manifests: Vec<Manifest>,
    },
    Authenticated {
        request: AuthRequest,
        config: Box<Config>,
        client: ImpartusClient,
        courses: Vec<Course>,
    },
    AuthFailed {
        request: AuthRequest,
        error: String,
    },
    SignInSaved {
        attempt_id: u64,
        result: Result<(), String>,
    },
    LecturesLoaded {
        catalog_epoch: u64,
        subject_id: i64,
        session_id: i64,
        lectures: Vec<Lecture>,
    },
    LecturesFailed {
        catalog_epoch: u64,
        subject_id: i64,
        session_id: i64,
        error: String,
    },
    StreamReady(Box<ReadyStream>),
    StreamFailed {
        request_id: u64,
        error: String,
    },
    LibraryRefreshed(Vec<Manifest>),
    DownloadProgress {
        ttid: i64,
        topic: String,
        completed: usize,
        total: usize,
        stage: String,
    },
    DownloadCompleted {
        ttid: i64,
        manifest: Box<Manifest>,
        library_warning: Option<String>,
    },
    DownloadFailed {
        ttid: i64,
        error: String,
    },
    ExternalMpvStatus(String),
    ProgressSaved(StreamProgressEntry),
}

/// One checkpoint request queued by the UI; the queue is drained serially so writes
/// and `ProgressSaved` notifications preserve submission order.
struct ProgressSaveRequest {
    ttid: i64,
    position_seconds: f64,
    duration_seconds: f64,
    completed: bool,
    view: View,
    quality: Quality,
}

fn emit_shared(tx: &mpsc::Sender<BackendEvent>, waker: &Mutex<Option<Waker>>, ev: BackendEvent) {
    let _ = tx.send(ev);
    let waker = waker.lock().ok().and_then(|g| g.clone());
    if let Some(w) = waker {
        w();
    }
}

/// Explicit paths may be new on first sign-in, but unreadable or invalid
/// settings are not permission to replace the file with defaults.
fn load_sign_in_config(path: &Path) -> Result<Config, String> {
    let reason = || {
        format!(
            "Cannot load {}. Fix or move the file to reset your settings.",
            path.display()
        )
    };
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Config::load_for_gui(Some(path)).map_err(|_| reason()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut cfg = Config::default();
            cfg.apply_env_overrides().map_err(|_| reason())?;
            cfg.apply_defaults();
            cfg.validate_without_credentials().map_err(|_| reason())?;
            Ok(cfg)
        }
        _ => Err(reason()),
    }
}

struct SignInSave {
    attempt_id: u64,
    config: Config,
    client: ImpartusClient,
}

async fn save_sign_in(path: PathBuf, cfg: Config, client: ImpartusClient) -> Result<(), String> {
    let cache_path = tokio::task::spawn_blocking(move || -> Result<PathBuf, String> {
        // Recheck at commit time: the file may have changed during authentication.
        let mut current = load_sign_in_config(&path).map_err(|_| {
            format!(
                "Config not saved: {} is unreadable or invalid.",
                path.display()
            )
        })?;
        if current.token_cache_path != cfg.token_cache_path {
            return Err("Config not saved: the session cache path changed during sign-in.".into());
        }
        current.username = cfg.username;
        current.password = cfg.password;
        current.base_url = cfg.base_url;
        current
            .save(&path)
            .map_err(|_| format!("Could not save config to {}.", path.display()))?;
        if let Ok(cache) = current.token_cache_path.canonicalize()
            && path.canonicalize().is_ok_and(|config| cache == config)
        {
            return Err("Config and session cache must use separate files.".into());
        }
        Ok(current.token_cache_path)
    })
    .await
    .map_err(|_| "Could not save config.")??;
    client
        .save_cached_login(&cache_path)
        .await
        .map_err(|_| "Config saved, but the session cache could not be updated.".to_string())
}

/// Cloneable handle owned by the Rune UI state for spawning async backend work.
#[derive(Clone)]
pub struct BackendBridge {
    rt: Arc<Runtime>,
    tx: mpsc::Sender<BackendEvent>,
    waker: Arc<Mutex<Option<Waker>>>,
    progress_tx: tokio_mpsc::UnboundedSender<ProgressSaveRequest>,
    config_path: PathBuf,
    sign_in_tx: tokio_mpsc::UnboundedSender<SignInSave>,
}

impl BackendBridge {
    pub fn new(config_override: Option<PathBuf>) -> (Self, mpsc::Receiver<BackendEvent>) {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .thread_name("impartus-gui-io")
            .build()
            .expect("build tokio runtime");
        let rt = Arc::new(rt);
        let (tx, rx) = mpsc::channel();
        let waker = Arc::new(Mutex::new(None));
        let (progress_tx, mut progress_rx) = tokio_mpsc::unbounded_channel::<ProgressSaveRequest>();

        let consumer_tx = tx.clone();
        let consumer_waker = Arc::clone(&waker);
        rt.spawn(async move {
            while let Some(req) = progress_rx.recv().await {
                let res = tokio::task::spawn_blocking(move || {
                    let path = default_stream_progress_path();
                    let mut store = StreamProgressStore::load(path)?;
                    let entry = store.upsert(
                        req.ttid,
                        req.position_seconds,
                        req.duration_seconds,
                        req.completed,
                        req.view,
                        req.quality,
                    )?;
                    if let Ok(mut lib) = Library::open(&default_library_path()) {
                        let _ = StreamProgressStore::sync_to_library(&mut lib, &entry);
                    }
                    Ok::<StreamProgressEntry, impartus_core::Error>(entry)
                })
                .await;
                if let Ok(Ok(entry)) = res {
                    emit_shared(
                        &consumer_tx,
                        &consumer_waker,
                        BackendEvent::ProgressSaved(entry),
                    );
                }
            }
        });

        // Serialize accepted saves so a slow older write cannot win a race.
        let config_path = config_override.unwrap_or_else(resolve_default_config_path);
        let save_path = config_path.clone();
        let save_tx = tx.clone();
        let save_waker = Arc::clone(&waker);
        let (sign_in_tx, mut saves) = tokio_mpsc::unbounded_channel::<SignInSave>();
        rt.spawn(async move {
            while let Some(save) = saves.recv().await {
                let result = save_sign_in(save_path.clone(), save.config, save.client).await;
                emit_shared(
                    &save_tx,
                    &save_waker,
                    BackendEvent::SignInSaved {
                        attempt_id: save.attempt_id,
                        result,
                    },
                );
            }
        });

        (
            Self {
                rt,
                tx,
                waker,
                progress_tx,
                config_path,
                sign_in_tx,
            },
            rx,
        )
    }

    pub fn set_waker(&self, waker: Waker) {
        if let Ok(mut guard) = self.waker.lock() {
            *guard = Some(waker);
        }
    }

    fn emit(&self, ev: BackendEvent) {
        emit_shared(&self.tx, &self.waker, ev);
    }

    /// Loads local config, saved stream progress, local SQLite library manifests,
    /// and auto-authenticates when credentials or a valid cached token exist.
    pub fn boot(&self) {
        let this = self.clone();
        self.rt.spawn(async move {
            let progress = StreamProgressStore::load(default_stream_progress_path())
                .map(|s| s.all().clone())
                .unwrap_or_default();
            let library_manifests = Library::open(&default_library_path())
                .and_then(|lib| lib.list_manifests())
                .unwrap_or_default();

            let loaded = load_sign_in_config(&this.config_path);
            let cfg = loaded.as_ref().ok();
            let has_credentials = cfg.is_some_and(|c| {
                !c.token.expose_secret().trim().is_empty()
                    || (!c.username.trim().is_empty()
                        && !c.password.expose_secret().trim().is_empty())
            });
            this.emit(BackendEvent::BootReady {
                config_path: this.config_path.clone(),
                base_url: cfg.map(|c| c.base_url.clone()).unwrap_or_default(),
                username: cfg.map(|c| c.username.clone()).unwrap_or_default(),
                has_credentials,
                config_error: loaded.as_ref().err().cloned(),
                progress,
                library_manifests,
            });

            if has_credentials && let Ok(cfg) = loaded {
                this.authenticate_and_fetch_courses(cfg).await;
            }
        });
    }

    /// Do not update shared settings, including the cache, until the UI accepts
    /// this exact attempt with a successfully fetched catalog.
    pub fn sign_in(&self, attempt_id: u64, base_url: String, username: String, password: String) {
        let this = self.clone();
        self.rt.spawn(async move {
            let request = AuthRequest::SignIn(attempt_id);
            let mut cfg = match load_sign_in_config(&this.config_path) {
                Ok(cfg) => cfg,
                Err(error) => {
                    this.emit(BackendEvent::AuthFailed { request, error });
                    return;
                }
            };
            if !base_url.trim().is_empty() {
                cfg.base_url = base_url.trim().to_string();
            }
            cfg.username = username.trim().to_string();
            cfg.password = SecretString::from(password);
            cfg.token = SecretString::from(String::new());
            cfg.apply_defaults();
            let result = async {
                cfg.validate()?;
                let client = ImpartusClient::from_config(&cfg)?;
                client
                    .login_with_credentials(&cfg.username, &cfg.password, None)
                    .await?;
                let courses = client.get_courses().await?;
                Ok::<_, impartus_core::Error>((client, courses))
            }
            .await;
            match result {
                Ok((client, courses)) => this.emit(BackendEvent::Authenticated {
                    request,
                    config: Box::new(cfg),
                    client,
                    courses,
                }),
                Err(e) => this.emit(BackendEvent::AuthFailed {
                    request,
                    error: scrub_text(&e.to_string()),
                }),
            }
        });
    }

    pub fn remember_sign_in(&self, attempt_id: u64, config: Config, client: ImpartusClient) {
        if self
            .sign_in_tx
            .send(SignInSave {
                attempt_id,
                config,
                client,
            })
            .is_err()
        {
            self.emit(BackendEvent::SignInSaved {
                attempt_id,
                result: Err("Could not queue config save.".into()),
            });
        }
    }

    async fn authenticate_and_fetch_courses(&self, cfg: Config) {
        let request = AuthRequest::Boot;
        let client = match ImpartusClient::from_config(&cfg) {
            Ok(c) => c,
            Err(e) => {
                self.emit(BackendEvent::AuthFailed {
                    request,
                    error: scrub_text(&e.to_string()),
                });
                return;
            }
        };
        let authed = match client.try_cached_login(&cfg).await {
            Ok(true) => Ok(()),
            _ if cfg.username.trim().is_empty()
                || cfg.password.expose_secret().trim().is_empty() =>
            {
                Err(impartus_core::Error::CredentialsRequired)
            }
            _ => {
                client
                    .login_with_credentials(&cfg.username, &cfg.password, None)
                    .await
            }
        };
        if let Err(e) = authed {
            self.emit(BackendEvent::AuthFailed {
                request,
                error: scrub_text(&e.to_string()),
            });
            return;
        }
        match client.get_courses().await {
            Ok(courses) => self.emit(BackendEvent::Authenticated {
                request,
                config: Box::new(cfg),
                client,
                courses,
            }),
            Err(e) => self.emit(BackendEvent::AuthFailed {
                request,
                error: scrub_text(&e.to_string()),
            }),
        }
    }

    pub fn refresh_courses(&self, generation: u64, client: ImpartusClient, cfg: Config) {
        let this = self.clone();
        self.rt.spawn(async move {
            match client.get_courses().await {
                Ok(courses) => this.emit(BackendEvent::Authenticated {
                    request: AuthRequest::Refresh(generation),
                    config: Box::new(cfg),
                    client,
                    courses,
                }),
                Err(e) => this.emit(BackendEvent::AuthFailed {
                    request: AuthRequest::Refresh(generation),
                    error: scrub_text(&e.to_string()),
                }),
            }
        });
    }

    pub fn fetch_lectures(
        &self,
        client: ImpartusClient,
        subject_id: i64,
        session_id: i64,
        catalog_epoch: u64,
    ) {
        let this = self.clone();
        self.rt.spawn(async move {
            match client.get_lectures(subject_id, session_id).await {
                Ok(mut lectures) => {
                    for lec in &mut lectures {
                        if lec.subject_id <= 0 {
                            lec.subject_id = subject_id;
                        }
                        if lec.session_id <= 0 {
                            lec.session_id = session_id;
                        }
                    }
                    this.emit(BackendEvent::LecturesLoaded {
                        catalog_epoch,
                        subject_id,
                        session_id,
                        lectures,
                    });
                }
                Err(e) => this.emit(BackendEvent::LecturesFailed {
                    catalog_epoch,
                    subject_id,
                    session_id,
                    error: scrub_text(&e.to_string()),
                }),
            }
        });
    }

    /// Fetches the lecture HLS playlist and starts a private loopback decrypting proxy.
    pub fn start_stream(
        &self,
        request_id: u64,
        client: ImpartusClient,
        lecture: Lecture,
        views: View,
        quality: Quality,
        resume_seconds: Option<f64>,
    ) {
        let this = self.clone();
        self.rt.spawn(async move {
            let playlist = match client
                .fetch_lecture_playlist(&lecture, quality, false)
                .await
            {
                Ok(p) => p,
                Err(e) => {
                    this.emit(BackendEvent::StreamFailed {
                        request_id,
                        error: scrub_text(&e.to_string()),
                    });
                    return;
                }
            };
            let opts = StreamOptions {
                // Expose both views on the proxy when available so switching Left/Right/Both is instant!
                views: View::Both,
                quality,
                audio_mode: AudioStreamMode::AutoGStreamer,
                ..Default::default()
            };
            let _ = views;
            match PlaybackStream::start(&client, playlist, opts).await {
                Ok(stream) => {
                    let ready = ReadyStream {
                        request_id,
                        lecture,
                        master_url: stream.master_url.clone(),
                        left_url: stream.left_url.clone(),
                        right_url: stream.right_url.clone(),
                        has_left: stream.has_left,
                        has_right: stream.has_right,
                        duration_seconds: stream.duration_seconds,
                        quality,
                        audio_mode: stream.audio_mode,
                        resume_seconds,
                        handle: stream,
                    };
                    this.emit(BackendEvent::StreamReady(Box::new(ready)));
                }
                Err(e) => this.emit(BackendEvent::StreamFailed {
                    request_id,
                    error: scrub_text(&e.to_string()),
                }),
            }
        });
    }

    pub fn shutdown_stream(&self, stream: PlaybackStream) {
        self.rt.spawn(async move {
            stream.shutdown().await;
        });
    }

    /// Queues a stream-only checkpoint. A single consumer drains the queue serially, so
    /// the file writes and `ProgressSaved` notifications keep submission order even when
    /// several periodic saves are pending.
    pub fn save_progress(
        &self,
        ttid: i64,
        position_seconds: f64,
        duration_seconds: f64,
        completed: bool,
        view: View,
        quality: Quality,
    ) {
        let _ = self.progress_tx.send(ProgressSaveRequest {
            ttid,
            position_seconds,
            duration_seconds,
            completed,
            view,
            quality,
        });
    }

    /// Downloads a lecture to disk in the background and records its manifest in `library.db`.
    pub fn download_lecture_bg(
        &self,
        client: ImpartusClient,
        mut cfg: Config,
        lecture: Lecture,
        view: View,
        quality: Quality,
    ) {
        let this = self.clone();
        self.rt.spawn(async move {
            cfg.views = view.as_str().to_string();
            cfg.quality = quality.as_str().to_string();
            let (ev_tx, mut ev_rx) = tokio::sync::mpsc::channel(32);
            let topic = lecture.topic.clone();
            let ttid = lecture.ttid;
            let forwarder_this = this.clone();
            let forwarder_topic = topic.clone();
            let forwarder = tokio::spawn(async move {
                while let Some(ev) = ev_rx.recv().await {
                    match ev {
                        DownloadEvent::LectureStarted { total_chunks, .. } => {
                            forwarder_this.emit(BackendEvent::DownloadProgress {
                                ttid,
                                topic: forwarder_topic.clone(),
                                completed: 0,
                                total: total_chunks,
                                stage: "Downloading".into(),
                            });
                        }
                        DownloadEvent::ChunkCompleted {
                            completed, total, ..
                        } => {
                            forwarder_this.emit(BackendEvent::DownloadProgress {
                                ttid,
                                topic: forwarder_topic.clone(),
                                completed,
                                total,
                                stage: "Downloading".into(),
                            });
                        }
                        DownloadEvent::MuxingStarted { .. } => {
                            forwarder_this.emit(BackendEvent::DownloadProgress {
                                ttid,
                                topic: forwarder_topic.clone(),
                                completed: 1,
                                total: 1,
                                stage: "Muxing".into(),
                            });
                        }
                        _ => {}
                    }
                }
            });

            let result = download_lecture(
                &client,
                &cfg,
                &lecture,
                DownloadLectureOptions {
                    producer: Producer {
                        name: "impartus-gui".into(),
                        version: impartus_core::VERSION.into(),
                    },
                    events: Some(ev_tx),
                    ..Default::default()
                },
            )
            .await;
            let _ = forwarder.await;

            match result {
                Ok(done) => {
                    let manifest = done.manifest;
                    let db_manifest = manifest.clone();
                    let lib_res = tokio::task::spawn_blocking(move || {
                        let mut lib = Library::open(&default_library_path())?;
                        lib.record_manifest(&db_manifest)?;
                        lib.list_manifests()
                    })
                    .await;
                    let warning = match lib_res {
                        Ok(Ok(all)) => {
                            this.emit(BackendEvent::LibraryRefreshed(all));
                            None
                        }
                        Ok(Err(e)) => Some(scrub_text(&e.to_string())),
                        Err(e) => Some(scrub_text(&e.to_string())),
                    };
                    this.emit(BackendEvent::DownloadCompleted {
                        ttid,
                        manifest: Box::new(manifest),
                        library_warning: warning,
                    });
                }
                Err(e) => this.emit(BackendEvent::DownloadFailed {
                    ttid,
                    error: scrub_text(&e.to_string()),
                }),
            }
        });
    }

    /// Launches an external `mpv` window attached to the active loopback proxy URL.
    pub fn launch_external_mpv(&self, url: String, start_seconds: f64) {
        let this = self.clone();
        self.rt.spawn(async move {
            match spawn_external_mpv(&url, start_seconds).await {
                Ok(mut child) => {
                    this.emit(BackendEvent::ExternalMpvStatus(
                        "Opened stream in external mpv".into(),
                    ));
                    let _ = child.wait().await;
                }
                Err(e) => this.emit(BackendEvent::ExternalMpvStatus(format!(
                    "Could not launch mpv: {e}"
                ))),
            }
        });
    }
}

/// The stream URL carries a capability token, so it goes to mpv as a stdin
/// playlist instead of on the command line where other local users can read it.
async fn spawn_external_mpv(
    url: &str,
    start_seconds: f64,
) -> std::io::Result<tokio::process::Child> {
    use tokio::io::AsyncWriteExt;

    let mut cmd = impartus_core::process::command("mpv");
    cmd.args(["--no-config", "--load-scripts=no"]);
    if start_seconds > 1.0 {
        cmd.arg(format!("--start={start_seconds:.1}"));
    }
    cmd.arg("--playlist=-")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = cmd.spawn()?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let written = async {
        stdin.write_all(format!("{url}\n").as_bytes()).await?;
        stdin.shutdown().await
    }
    .await;
    if let Err(e) = written {
        let _ = child.kill().await;
        return Err(e);
    }
    Ok(child)
}

pub fn index_manifests_by_ttid(manifests: &[Manifest]) -> HashMap<i64, Vec<Manifest>> {
    let mut by_ttid: HashMap<i64, Vec<Manifest>> = HashMap::new();
    for m in manifests {
        by_ttid.entry(m.lecture.ttid).or_default().push(m.clone());
    }
    by_ttid
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use bytes::Bytes;
    use http::{Request, Response, StatusCode};
    use http_body_util::Full;
    use hyper::body::Incoming;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use std::convert::Infallible;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::net::TcpListener;

    fn response(status: StatusCode, body: &'static [u8]) -> Response<Full<Bytes>> {
        let mut resp = Response::new(Full::new(Bytes::from_static(body)));
        *resp.status_mut() = status;
        resp
    }

    #[test]
    fn config_defaults_only_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert!(load_sign_in_config(&path).is_ok());
        assert!(!path.exists());
        assert!(load_sign_in_config(dir.path()).is_err());
        for bytes in ["{", r#"{"numWorkers":99}"#, r#"{"numWorkers":"SENSITIVE"}"#] {
            std::fs::write(&path, bytes).unwrap();
            let error = load_sign_in_config(&path).unwrap_err();
            assert!(error.contains("Fix or move"));
            assert!(!error.contains("SENSITIVE"));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), bytes);
        }
    }

    pub(crate) fn sign_in_server(
        io: &Runtime,
        seen: Arc<Mutex<Vec<String>>>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        io.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let seen_server = Arc::clone(&seen);
            let server = tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let seen_conn = Arc::clone(&seen_server);
                    tokio::spawn(async move {
                        let io = TokioIo::new(stream);
                        let svc = service_fn(move |req: Request<Incoming>| {
                            let seen = Arc::clone(&seen_conn);
                            async move {
                                let method = req.method().clone();
                                let path = req.uri().path().to_string();
                                let auth = req
                                    .headers()
                                    .get(http::header::AUTHORIZATION)
                                    .and_then(|value| value.to_str().ok())
                                    .unwrap_or("")
                                    .to_string();
                                seen.lock().unwrap().push(format!("{method} {path}"));
                                let resp = match (method.as_str(), path.as_str()) {
                                    // The saved token is still valid, so the cached-login
                                    // path would silently keep the previous account.
                                    ("GET", "/api/user/profile")
                                        if auth == "Bearer cached-alice" =>
                                    {
                                        response(StatusCode::OK, b"{}")
                                    }
                                    ("POST", "/api/auth/signin" | "/empty/auth/signin" | "/failure/auth/signin") => response(
                                        StatusCode::OK,
                                        br#"{"token":"fresh-bob"}"#,
                                    ),
                                    ("GET", "/empty/subjects") => response(StatusCode::OK, b"[]"),
                                    ("GET", "/failure/subjects") => response(StatusCode::SERVICE_UNAVAILABLE, b""),
                                    ("GET", "/api/subjects")
                                        if auth == "Bearer fresh-bob" =>
                                    {
                                        response(
                                            StatusCode::OK,
                                            br#"[{"subjectName":"Bob Subject","subjectId":2,"sessionId":2027}]"#,
                                        )
                                    }
                                    ("GET", "/api/subjects") => response(
                                        StatusCode::OK,
                                        br#"[{"subjectName":"Alice Subject","subjectId":1,"sessionId":2026}]"#,
                                    ),
                                    _ => response(StatusCode::UNAUTHORIZED, b""),
                                };
                                Ok::<_, Infallible>(resp)
                            }
                        });
                        let _ = http1::Builder::new().serve_connection(io, svc).await;
                    });
                }
            });
            (format!("http://{addr}"), server)
        })
    }

    #[test]
    fn explicit_sign_in_rejects_a_previous_cached_account() {
        let io = tokio::runtime::Runtime::new().unwrap();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let (host, server) = sign_in_server(&io, seen.clone());
        let base_url = format!("{host}/api");
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.json");
        let token_path = dir.path().join(".token");
        std::fs::write(
            &cfg_path,
            format!(
                r#"{{"username":"alice","password":"alicepw","baseUrl":"{base_url}","token":"cached-alice","tokenCachePath":"{}"}}"#,
                token_path.display()
            ),
        )
        .unwrap();

        let (bridge, rx) = BackendBridge::new(Some(cfg_path));
        bridge.sign_in(1, base_url, "bob".into(), "bobpw".into());

        let ev = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("explicit sign-in should emit a terminal event");
        match ev {
            BackendEvent::Authenticated {
                request: AuthRequest::SignIn(1),
                courses,
                ..
            } => {
                assert_eq!(courses.len(), 1);
                assert_eq!(courses[0].subject_name, "Bob Subject");
            }
            _ => panic!("explicit sign-in did not authenticate the entered account"),
        }
        assert!(
            !token_path.exists(),
            "the UI has not yet accepted this result"
        );
        let seen = seen.lock().unwrap();
        assert!(
            seen.iter().any(|entry| entry == "POST /api/auth/signin"),
            "explicit sign-in must exchange the entered credentials; saw {seen:?}"
        );
        server.abort();
    }
}
