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
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex, mpsc};
use tokio::runtime::Runtime;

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

pub enum BackendEvent {
    BootReady {
        config_path: PathBuf,
        base_url: String,
        username: String,
        has_credentials: bool,
        progress: BTreeMap<i64, StreamProgressEntry>,
        library_manifests: Vec<Manifest>,
    },
    Authenticated {
        config: Box<Config>,
        client: ImpartusClient,
        courses: Vec<Course>,
    },
    AuthFailed(String),
    LecturesLoaded {
        subject_id: i64,
        lectures: Vec<Lecture>,
    },
    LecturesFailed {
        subject_id: i64,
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

/// Cloneable handle owned by the Rune UI state for spawning async backend work.
#[derive(Clone)]
pub struct BackendBridge {
    rt: Arc<Runtime>,
    tx: mpsc::Sender<BackendEvent>,
    waker: Arc<Mutex<Option<Waker>>>,
    config_override: Option<PathBuf>,
}

impl BackendBridge {
    pub fn new(config_override: Option<PathBuf>) -> (Self, mpsc::Receiver<BackendEvent>) {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .thread_name("impartus-gui-io")
            .build()
            .expect("build tokio runtime");
        let (tx, rx) = mpsc::channel();
        (
            Self {
                rt: Arc::new(rt),
                tx,
                waker: Arc::new(Mutex::new(None)),
                config_override,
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
        let _ = self.tx.send(ev);
        let waker = self.waker.lock().ok().and_then(|g| g.clone());
        if let Some(w) = waker {
            w();
        }
    }

    /// Loads local config, saved stream progress, local SQLite library manifests,
    /// and auto-authenticates when credentials or a valid cached token exist.
    pub fn boot(&self) {
        let this = self.clone();
        self.rt.spawn(async move {
            let cfg_path = this
                .config_override
                .clone()
                .unwrap_or_else(resolve_default_config_path);
            let progress = StreamProgressStore::load(default_stream_progress_path())
                .map(|s| s.all().clone())
                .unwrap_or_default();
            let library_manifests = Library::open(&default_library_path())
                .and_then(|lib| lib.list_manifests())
                .unwrap_or_default();

            let loaded = Config::load_for_gui(this.config_override.as_deref());
            let (cfg, has_creds) = match loaded {
                Ok(c) => {
                    let ready = !c.token.expose_secret().trim().is_empty()
                        || (!c.username.trim().is_empty()
                            && !c.password.expose_secret().trim().is_empty());
                    (c, ready)
                }
                Err(_) => (Config::default(), false),
            };

            this.emit(BackendEvent::BootReady {
                config_path: cfg_path,
                base_url: cfg.base_url.clone(),
                username: cfg.username.clone(),
                has_credentials: has_creds,
                progress,
                library_manifests,
            });

            if has_creds {
                this.authenticate_and_fetch_courses(cfg).await;
            }
        });
    }

    /// Authenticates with user-provided credentials, optionally saves atomic `0600` config,
    /// and fetches enrolled courses.
    pub fn sign_in(
        &self,
        base_url: String,
        username: String,
        password: String,
        remember_config: bool,
    ) {
        let this = self.clone();
        self.rt.spawn(async move {
            let cfg_path = this
                .config_override
                .clone()
                .unwrap_or_else(resolve_default_config_path);
            let mut cfg = Config::load_for_gui(this.config_override.as_deref())
                .unwrap_or_else(|_| Config::default());
            if !base_url.trim().is_empty() {
                cfg.base_url = base_url.trim().to_string();
            }
            cfg.username = username.trim().to_string();
            cfg.password = SecretString::from(password);
            cfg.apply_defaults();
            if let Err(e) = cfg.validate() {
                this.emit(BackendEvent::AuthFailed(scrub_text(&e.to_string())));
                return;
            }
            let client = match ImpartusClient::from_config(&cfg) {
                Ok(c) => c,
                Err(e) => {
                    this.emit(BackendEvent::AuthFailed(scrub_text(&e.to_string())));
                    return;
                }
            };
            if let Err(e) = client.login(&cfg).await {
                this.emit(BackendEvent::AuthFailed(scrub_text(&e.to_string())));
                return;
            }
            if remember_config {
                let _ = cfg.save(&cfg_path);
            }
            match client.get_courses().await {
                Ok(courses) => this.emit(BackendEvent::Authenticated {
                    config: Box::new(cfg),
                    client,
                    courses,
                }),
                Err(e) => this.emit(BackendEvent::AuthFailed(scrub_text(&e.to_string()))),
            }
        });
    }

    async fn authenticate_and_fetch_courses(&self, cfg: Config) {
        let client = match ImpartusClient::from_config(&cfg) {
            Ok(c) => c,
            Err(e) => {
                self.emit(BackendEvent::AuthFailed(scrub_text(&e.to_string())));
                return;
            }
        };
        let authed = match client.try_cached_login(&cfg).await {
            Ok(true) => Ok(()),
            _ => client.login(&cfg).await,
        };
        if let Err(e) = authed {
            self.emit(BackendEvent::AuthFailed(scrub_text(&e.to_string())));
            return;
        }
        match client.get_courses().await {
            Ok(courses) => self.emit(BackendEvent::Authenticated {
                config: Box::new(cfg),
                client,
                courses,
            }),
            Err(e) => self.emit(BackendEvent::AuthFailed(scrub_text(&e.to_string()))),
        }
    }

    pub fn refresh_courses(&self, client: ImpartusClient, cfg: Config) {
        let this = self.clone();
        self.rt.spawn(async move {
            match client.get_courses().await {
                Ok(courses) => this.emit(BackendEvent::Authenticated {
                    config: Box::new(cfg),
                    client,
                    courses,
                }),
                Err(e) => this.emit(BackendEvent::AuthFailed(scrub_text(&e.to_string()))),
            }
        });
    }

    pub fn fetch_lectures(&self, client: ImpartusClient, subject_id: i64, session_id: i64) {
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
                        subject_id,
                        lectures,
                    });
                }
                Err(e) => this.emit(BackendEvent::LecturesFailed {
                    subject_id,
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

    /// Saves a stream-only checkpoint atomically and syncs to SQLite `playback` if downloaded.
    pub fn save_progress(
        &self,
        ttid: i64,
        position_seconds: f64,
        duration_seconds: f64,
        completed: bool,
        view: View,
        quality: Quality,
    ) {
        let this = self.clone();
        self.rt.spawn(async move {
            let path = default_stream_progress_path();
            let res = tokio::task::spawn_blocking(move || {
                let mut store = StreamProgressStore::load(path)?;
                let entry = store.upsert(
                    ttid,
                    position_seconds,
                    duration_seconds,
                    completed,
                    view,
                    quality,
                )?;
                if let Ok(mut lib) = Library::open(&default_library_path()) {
                    let _ = StreamProgressStore::sync_to_library(&mut lib, &entry);
                }
                Ok::<StreamProgressEntry, impartus_core::Error>(entry)
            })
            .await;
            if let Ok(Ok(entry)) = res {
                this.emit(BackendEvent::ProgressSaved(entry));
            }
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
                        version: env!("CARGO_PKG_VERSION").into(),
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
            let mut cmd = tokio::process::Command::new("mpv");
            cmd.arg("--no-config");
            if start_seconds > 1.0 {
                cmd.arg(format!("--start={start_seconds:.1}"));
            }
            cmd.arg("--").arg(&url);
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            match cmd.spawn() {
                Ok(_) => this.emit(BackendEvent::ExternalMpvStatus(
                    "Opened stream in external mpv".into(),
                )),
                Err(e) => this.emit(BackendEvent::ExternalMpvStatus(format!(
                    "Could not launch mpv: {e}"
                ))),
            }
        });
    }
}

pub fn index_manifests_by_ttid(manifests: &[Manifest]) -> HashMap<i64, Vec<Manifest>> {
    let mut by_ttid: HashMap<i64, Vec<Manifest>> = HashMap::new();
    for m in manifests {
        by_ttid.entry(m.lecture.ttid).or_default().push(m.clone());
    }
    by_ttid
}
