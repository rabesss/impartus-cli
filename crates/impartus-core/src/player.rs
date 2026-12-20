//! Supervised `mpv` JSON IPC transport and client.
//! Enforces a 1 MiB IPC frame cap, allowlisted protocol errors, bounded event
//! fan-out, loopback playback URL validation, and process-group teardown.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, Notify, oneshot};
use url::Url;
use uuid::Uuid;

use crate::error::{Error, Result};

pub const MAX_IPC_FRAME_BYTES: usize = 1 << 20; // 1 MiB
pub const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const DEFAULT_QUIT_TIMEOUT: Duration = Duration::from_secs(2);
pub const DEFAULT_KILL_TIMEOUT: Duration = Duration::from_secs(2);
pub const DEFAULT_MAX_PENDING: usize = 64;
pub const DEFAULT_EVENT_BUFFER: usize = 128;
pub const MAX_UNIX_SOCKET_PATH_BYTES: usize = 103;

pub const OBSERVED_PROPERTIES: &[&str] = &[
    "pause",
    "time-pos",
    "duration",
    "volume",
    "mute",
    "speed",
    "playlist-pos",
    "core-idle",
    "eof-reached",
];

const ALLOWED_MPV_ERRORS: &[&str] = &[
    "event queue full",
    "memory allocation error",
    "command not found",
    "invalid parameter",
    "property unavailable",
    "property error",
    "loading failed",
    "error running command",
    "unknown error",
];

/// Maps any raw mpv protocol error string to its allowlisted static variant.
pub fn safe_mpv_error(raw: &str) -> &'static str {
    let trimmed = raw.trim();
    for &allowed in ALLOWED_MPV_ERRORS {
        if trimmed.eq_ignore_ascii_case(allowed) {
            return allowed;
        }
    }
    "unknown error"
}

/// Validates that a playback URL is strictly loopback `http://127.0.0.1:<port>/.../master.m3u8`
/// with no userinfo, query string, or fragment.
pub fn validate_loopback_playback_url(raw: &str) -> Result<String> {
    let parsed = Url::parse(raw)?;
    if parsed.scheme() != "http" {
        return Err(Error::InvalidSelection(
            "playback URL must use http scheme".into(),
        ));
    }
    if parsed.host_str() != Some("127.0.0.1") {
        return Err(Error::InvalidSelection(
            "playback URL must target loopback 127.0.0.1".into(),
        ));
    }
    if parsed.port().is_none() {
        return Err(Error::InvalidSelection(
            "playback URL must include an explicit loopback port".into(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(Error::InvalidSelection(
            "playback URL must not contain userinfo".into(),
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(Error::InvalidSelection(
            "playback URL must not contain query or fragment".into(),
        ));
    }
    if !parsed.path().ends_with("/master.m3u8") {
        return Err(Error::InvalidSelection(
            "playback URL path must end with /master.m3u8".into(),
        ));
    }
    Ok(parsed.to_string())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlayerEvent {
    pub event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_error: Option<bool>,
}

struct EventQueue {
    buf: VecDeque<PlayerEvent>,
    cap: usize,
    closed: bool,
}

#[derive(Clone)]
struct SharedEventBus {
    queue: Arc<Mutex<EventQueue>>,
    notify: Arc<Notify>,
}

impl SharedEventBus {
    fn new(cap: usize) -> Self {
        Self {
            queue: Arc::new(Mutex::new(EventQueue {
                buf: VecDeque::with_capacity(cap),
                cap: cap.max(1),
                closed: false,
            })),
            notify: Arc::new(Notify::new()),
        }
    }

    async fn push(&self, ev: PlayerEvent) {
        let mut q = self.queue.lock().await;
        if q.closed {
            return;
        }
        if q.buf.len() >= q.cap {
            q.buf.pop_front();
        }
        q.buf.push_back(ev);
        drop(q);
        self.notify.notify_waiters();
    }

    async fn close(&self) {
        let mut q = self.queue.lock().await;
        q.closed = true;
        drop(q);
        self.notify.notify_waiters();
    }

    async fn recv(&self) -> Option<PlayerEvent> {
        loop {
            let notified = self.notify.notified();
            {
                let mut q = self.queue.lock().await;
                if let Some(ev) = q.buf.pop_front() {
                    return Some(ev);
                }
                if q.closed {
                    return None;
                }
            }
            notified.await;
        }
    }
}

type PendingMap = HashMap<i64, oneshot::Sender<Result<Value>>>;

struct IpcState {
    pending: PendingMap,
    disconnected: Option<String>,
}

fn lock_state(state: &StdMutex<IpcState>) -> MutexGuard<'_, IpcState> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Marks the client disconnected (keeping the first reason) and fails every pending command.
fn disconnect(state: &StdMutex<IpcState>, reason: &str) {
    let drained: Vec<oneshot::Sender<Result<Value>>> = {
        let mut st = lock_state(state);
        if st.disconnected.is_none() {
            st.disconnected = Some(reason.to_string());
        }
        st.pending.drain().map(|(_, tx)| tx).collect()
    };
    for tx in drained {
        let _ = tx.send(Err(Error::PlayerDisconnected(reason.to_string())));
    }
}

/// Removes a command's `pending` entry however its future ends. A command
/// dropped mid-write may have left a partial frame on the socket, so that
/// case also disconnects the client.
struct PendingGuard<'a> {
    state: &'a StdMutex<IpcState>,
    req_id: i64,
    writing: AtomicBool,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        lock_state(self.state).pending.remove(&self.req_id);
        if *self.writing.get_mut() {
            disconnect(self.state, "player command cancelled mid-write");
        }
    }
}

/// Asynchronous JSON-IPC client for `mpv` with 1 MiB line cap, `request_id`
/// correlation, and bounded drop-oldest event fan-out.
pub struct IpcClient {
    writer: Arc<Mutex<Box<dyn AsyncWrite + Unpin + Send>>>,
    state: Arc<StdMutex<IpcState>>,
    next_id: AtomicI64,
    max_pending: usize,
    command_timeout: Duration,
    events: SharedEventBus,
    reader_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl IpcClient {
    pub fn from_io<R, W>(reader: R, writer: W, command_timeout: Duration) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let state = Arc::new(StdMutex::new(IpcState {
            pending: HashMap::new(),
            disconnected: None,
        }));
        let events = SharedEventBus::new(DEFAULT_EVENT_BUFFER);
        let state_bg = state.clone();
        let events_bg = events.clone();

        let handle = tokio::spawn(async move {
            let mut buf_reader = BufReader::new(reader);
            let mut line_buf: Vec<u8> = Vec::with_capacity(4096);
            loop {
                line_buf.clear();
                let mut limited = (&mut buf_reader).take((MAX_IPC_FRAME_BYTES + 1) as u64);
                match limited.read_until(b'\n', &mut line_buf).await {
                    Ok(0) => {
                        shutdown_state(&state_bg, &events_bg, "EOF on player IPC").await;
                        break;
                    }
                    Ok(n) => {
                        if n > MAX_IPC_FRAME_BYTES {
                            shutdown_state(
                                &state_bg,
                                &events_bg,
                                "player IPC frame exceeded 1 MiB limit",
                            )
                            .await;
                            break;
                        }
                        if line_buf.last() == Some(&b'\n') {
                            line_buf.pop();
                        }
                        if line_buf.last() == Some(&b'\r') {
                            line_buf.pop();
                        }
                        if line_buf.is_empty() {
                            continue;
                        }
                        let parsed: Value = match serde_json::from_slice(&line_buf) {
                            Ok(v) => v,
                            Err(_) => {
                                shutdown_state(
                                    &state_bg,
                                    &events_bg,
                                    "malformed JSON frame on player IPC",
                                )
                                .await;
                                break;
                            }
                        };
                        if let Some(req_id) = parsed.get("request_id").and_then(Value::as_i64) {
                            let tx = lock_state(&state_bg).pending.remove(&req_id);
                            if let Some(tx) = tx {
                                let err_str = parsed
                                    .get("error")
                                    .and_then(Value::as_str)
                                    .unwrap_or("unknown error");
                                let res = if err_str == "success" {
                                    Ok(parsed.get("data").cloned().unwrap_or(Value::Null))
                                } else {
                                    Err(Error::PlayerCommandFailed(safe_mpv_error(err_str)))
                                };
                                let _ = tx.send(res);
                            }
                        } else if let Some(ev_name) = parsed.get("event").and_then(Value::as_str) {
                            let mut ev = PlayerEvent {
                                event: ev_name.to_string(),
                                name: parsed
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .map(str::to_string),
                                data: parsed.get("data").cloned(),
                                reason: parsed
                                    .get("reason")
                                    .and_then(Value::as_str)
                                    .map(str::to_string),
                                auth_error: None,
                            };
                            if ev_name == "end-file"
                                && parsed
                                    .get("file_error")
                                    .and_then(Value::as_str)
                                    .is_some_and(is_http_auth_failure)
                            {
                                // The raw file_error never reaches public events.
                                ev.auth_error = Some(true);
                            }
                            events_bg.push(ev).await;
                        }
                    }
                    Err(e) => {
                        shutdown_state(
                            &state_bg,
                            &events_bg,
                            &format!("player IPC read error: {e}"),
                        )
                        .await;
                        break;
                    }
                }
            }
        });

        Self {
            writer: Arc::new(Mutex::new(Box::new(writer))),
            state,
            next_id: AtomicI64::new(1),
            max_pending: DEFAULT_MAX_PENDING,
            command_timeout,
            events,
            reader_task: Mutex::new(Some(handle)),
        }
    }

    /// Sends one command and waits for its correlated reply. A write failure
    /// or timeout disconnects the client so later commands fail fast.
    pub async fn command(&self, name: &str, args: Vec<Value>) -> Result<Value> {
        let req_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut cmd_vec = Vec::with_capacity(args.len() + 1);
        cmd_vec.push(Value::String(name.to_string()));
        cmd_vec.extend(args);
        let payload = json!({ "command": cmd_vec, "request_id": req_id });
        let mut encoded = serde_json::to_vec(&payload)?;
        encoded.push(b'\n');

        let (tx, rx) = oneshot::channel();
        {
            let mut st = lock_state(&self.state);
            if let Some(reason) = &st.disconnected {
                return Err(Error::PlayerDisconnected(reason.clone()));
            }
            if st.pending.len() >= self.max_pending {
                return Err(Error::PlayerPendingLimit);
            }
            st.pending.insert(req_id, tx);
        }
        let guard = PendingGuard {
            state: &self.state,
            req_id,
            writing: AtomicBool::new(false),
        };

        let write_res = tokio::time::timeout(self.command_timeout, async {
            let mut w = self.writer.lock().await;
            guard.writing.store(true, Ordering::Relaxed);
            w.write_all(&encoded).await?;
            w.flush().await?;
            guard.writing.store(false, Ordering::Relaxed);
            std::io::Result::Ok(())
        })
        .await;
        if !matches!(write_res, Ok(Ok(()))) {
            let reason = format!("failed to send player command {name:?}");
            disconnect(&self.state, &reason);
            return Err(Error::PlayerDisconnected(reason));
        }

        match tokio::time::timeout(self.command_timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(Error::PlayerDisconnected(
                "player IPC closed before response".into(),
            )),
            Err(_) => {
                let reason = format!("timed out waiting for player command {name:?}");
                disconnect(&self.state, &reason);
                Err(Error::PlayerDisconnected(reason))
            }
        }
    }

    pub async fn next_event(&self) -> Option<PlayerEvent> {
        self.events.recv().await
    }

    pub async fn load(&self, playback_url: &str) -> Result<()> {
        let safe_url = validate_loopback_playback_url(playback_url)?;
        self.command("loadfile", vec![json!(safe_url), json!("replace")])
            .await?;
        Ok(())
    }

    pub async fn pause(&self, paused: bool) -> Result<()> {
        self.command("set_property", vec![json!("pause"), json!(paused)])
            .await?;
        Ok(())
    }

    pub async fn seek_relative(&self, seconds: f64) -> Result<()> {
        self.command("seek", vec![json!(seconds), json!("relative")])
            .await?;
        Ok(())
    }

    pub async fn seek_absolute(&self, seconds: f64) -> Result<()> {
        self.command("seek", vec![json!(seconds), json!("absolute")])
            .await?;
        Ok(())
    }

    pub async fn set_volume(&self, volume: f64) -> Result<()> {
        self.command("set_property", vec![json!("volume"), json!(volume)])
            .await?;
        Ok(())
    }

    pub async fn set_mute(&self, muted: bool) -> Result<()> {
        self.command("set_property", vec![json!("mute"), json!(muted)])
            .await?;
        Ok(())
    }

    pub async fn set_speed(&self, speed: f64) -> Result<()> {
        self.command("set_property", vec![json!("speed"), json!(speed)])
            .await?;
        Ok(())
    }

    pub async fn cycle_video(&self) -> Result<()> {
        self.command("cycle", vec![json!("vid")]).await?;
        Ok(())
    }

    pub async fn observe_default_properties(&self) -> Result<()> {
        for (idx, prop) in OBSERVED_PROPERTIES.iter().enumerate() {
            let obs_id = (idx + 1) as i64;
            self.command("observe_property", vec![json!(obs_id), json!(prop)])
                .await?;
        }
        Ok(())
    }

    pub async fn quit(&self) -> Result<()> {
        let _ = self.command("quit", vec![]).await;
        Ok(())
    }

    pub async fn shutdown(&self) {
        shutdown_state(&self.state, &self.events, "client closed").await;
        if let Some(handle) = self.reader_task.lock().await.take() {
            handle.abort();
        }
    }
}

async fn shutdown_state(state: &StdMutex<IpcState>, events: &SharedEventBus, reason: &str) {
    disconnect(state, reason);
    events.close().await;
}

/// Reports whether an mpv `file_error` carries an HTTP 401 or 403 status: the
/// code must be its own word, introduced by `HTTP`, `HTTP/x.y`, `error`,
/// `returned`, `status` or `code`.
fn is_http_auth_failure(raw: &str) -> bool {
    let words: Vec<&str> = raw
        .split_ascii_whitespace()
        .map(|w| w.trim_matches(|c: char| matches!(c, ':' | ',' | ';' | '(' | ')')))
        .collect();
    words.windows(2).any(|pair| {
        let lead = pair[0].to_ascii_lowercase();
        matches!(pair[1], "401" | "403")
            && (lead == "http"
                || lead.starts_with("http/")
                || matches!(lead.as_str(), "error" | "returned" | "status" | "code"))
    })
}

#[derive(Debug, Clone)]
pub struct PlayerOptions {
    pub mpv_bin: PathBuf,
    pub runtime_base: Option<PathBuf>,
    pub vo: Option<String>,
    pub ao: Option<String>,
    pub connect_timeout: Duration,
    pub command_timeout: Duration,
    pub quit_timeout: Duration,
    pub kill_timeout: Duration,
}

impl Default for PlayerOptions {
    fn default() -> Self {
        Self {
            mpv_bin: PathBuf::from("mpv"),
            runtime_base: None,
            vo: None,
            ao: None,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            command_timeout: DEFAULT_COMMAND_TIMEOUT,
            quit_timeout: DEFAULT_QUIT_TIMEOUT,
            kill_timeout: DEFAULT_KILL_TIMEOUT,
        }
    }
}

struct ReservedRuntime {
    dir: PathBuf,
    socket_path: PathBuf,
    owns_dir: bool,
}

impl ReservedRuntime {
    fn cleanup(&self) {
        let _ = fs::remove_file(&self.socket_path);
        if self.owns_dir {
            let _ = fs::remove_dir(&self.dir);
        }
    }
}

impl Drop for ReservedRuntime {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn reserve_runtime_socket(runtime_base: Option<&Path>) -> Result<ReservedRuntime> {
    #[cfg(not(unix))]
    {
        let _ = runtime_base;
        return Err(Error::InvalidConfig(
            "supervised mpv Unix socket IPC requires Unix".into(),
        ));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let (dir, owns_dir) = if let Some(base) = runtime_base {
            (base.to_path_buf(), false)
        } else if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
            let trimmed = xdg.trim();
            if !trimmed.is_empty() {
                (PathBuf::from(trimmed).join("impartus"), false)
            } else {
                let unique = format!("impartus-rt-{}", &Uuid::new_v4().simple().to_string()[..8]);
                (std::env::temp_dir().join(unique), true)
            }
        } else {
            let unique = format!("impartus-rt-{}", &Uuid::new_v4().simple().to_string()[..8]);
            (std::env::temp_dir().join(unique), true)
        };

        if !dir.exists() {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)?;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
        let meta = fs::symlink_metadata(&dir)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(Error::InvalidConfig(format!(
                "runtime directory is not a real directory: {}",
                dir.display()
            )));
        }
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(Error::InvalidConfig(format!(
                "runtime directory {} must have 0700 permissions",
                dir.display()
            )));
        }
        // SAFETY: `geteuid` has no preconditions and always succeeds.
        let uid = unsafe { libc::geteuid() };
        if meta.uid() != uid {
            return Err(Error::InvalidConfig(format!(
                "runtime directory {} is not owned by current user",
                dir.display()
            )));
        }

        let suffix = &Uuid::new_v4().simple().to_string()[..8];
        let sock_name = format!("p-{}-{suffix}", std::process::id());
        let socket_path = dir.join(sock_name);
        let sock_bytes = socket_path.to_string_lossy().len();
        if sock_bytes > MAX_UNIX_SOCKET_PATH_BYTES {
            return Err(Error::InvalidConfig(format!(
                "Unix IPC socket path exceeds {MAX_UNIX_SOCKET_PATH_BYTES} bytes: {}",
                socket_path.display()
            )));
        }
        if fs::symlink_metadata(&socket_path).is_ok() {
            return Err(Error::InvalidConfig(format!(
                "reserved IPC socket path already exists: {}",
                socket_path.display()
            )));
        }

        Ok(ReservedRuntime {
            dir,
            socket_path,
            owns_dir,
        })
    }
}

/// Validates that a private Unix IPC socket path can be reserved cleanly without spawning `mpv`.
pub fn check_runtime(runtime_base: Option<&Path>) -> Result<()> {
    let reserved = reserve_runtime_socket(runtime_base)?;
    reserved.cleanup();
    Ok(())
}

/// Supervised `mpv` child process bound to a private Unix JSON-IPC socket.
pub struct PlayerSession {
    client: IpcClient,
    child: Mutex<tokio::process::Child>,
    runtime: ReservedRuntime,
    quit_timeout: Duration,
    kill_timeout: Duration,
}

impl PlayerSession {
    #[cfg(unix)]
    pub async fn start(opts: PlayerOptions) -> Result<Self> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};

        let runtime = reserve_runtime_socket(opts.runtime_base.as_deref())?;
        let mut cmd = crate::process::command(&opts.mpv_bin);
        cmd.args([
            "--idle=yes",
            "--no-config",
            "--load-scripts=no",
            "--no-terminal",
            "--force-window=yes",
        ]);
        cmd.arg(format!(
            "--input-ipc-server={}",
            runtime.socket_path.display()
        ));
        if let Some(vo) = &opts.vo {
            cmd.arg(format!("--vo={vo}"));
        }
        if let Some(ao) = &opts.ao {
            cmd.arg(format!("--ao={ao}"));
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        cmd.process_group(0);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                runtime.cleanup();
                return Err(Error::Io(e));
            }
        };

        let deadline = Instant::now() + opts.connect_timeout;
        // SAFETY: `geteuid` has no preconditions.
        let uid = unsafe { libc::geteuid() };

        let stream = loop {
            if let Ok(Some(status)) = child.try_wait() {
                runtime.cleanup();
                return Err(Error::PlayerDisconnected(format!(
                    "mpv exited before IPC ready ({status})"
                )));
            }
            if let Ok(meta) = fs::symlink_metadata(&runtime.socket_path)
                && meta.file_type().is_socket()
                && meta.uid() == uid
            {
                let _ =
                    fs::set_permissions(&runtime.socket_path, fs::Permissions::from_mode(0o600));
                if let Ok(s) = tokio::net::UnixStream::connect(&runtime.socket_path).await {
                    break s;
                }
            }
            if Instant::now() >= deadline {
                let _ = child.kill().await;
                let _ = child.wait().await;
                runtime.cleanup();
                return Err(Error::PlayerDisconnected(
                    "timed out waiting for mpv IPC socket".into(),
                ));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };

        let (reader, writer) = stream.into_split();
        let client = IpcClient::from_io(reader, writer, opts.command_timeout);
        if let Err(e) = client.observe_default_properties().await {
            client.shutdown().await;
            let _ = child.kill().await;
            let _ = child.wait().await;
            runtime.cleanup();
            return Err(e);
        }

        Ok(Self {
            client,
            child: Mutex::new(child),
            runtime,
            quit_timeout: opts.quit_timeout,
            kill_timeout: opts.kill_timeout,
        })
    }

    pub fn client(&self) -> &IpcClient {
        &self.client
    }

    pub async fn load(&self, playback_url: &str) -> Result<()> {
        self.client.load(playback_url).await
    }

    pub async fn pause(&self, paused: bool) -> Result<()> {
        self.client.pause(paused).await
    }

    pub async fn seek_relative(&self, seconds: f64) -> Result<()> {
        self.client.seek_relative(seconds).await
    }

    pub async fn seek_absolute(&self, seconds: f64) -> Result<()> {
        self.client.seek_absolute(seconds).await
    }

    pub async fn set_volume(&self, volume: f64) -> Result<()> {
        self.client.set_volume(volume).await
    }

    pub async fn set_mute(&self, muted: bool) -> Result<()> {
        self.client.set_mute(muted).await
    }

    pub async fn set_speed(&self, speed: f64) -> Result<()> {
        self.client.set_speed(speed).await
    }

    pub async fn cycle_video(&self) -> Result<()> {
        self.client.cycle_video().await
    }

    /// Gracefully quits `mpv`, escalating to `SIGTERM` then `SIGKILL` on its
    /// process group, and returns its exit status. A status that is not
    /// success (a non-zero code, or a signal including our own escalation)
    /// means mpv did not end cleanly.
    pub async fn close(&self) -> Result<ExitStatus> {
        let _ = self.client.quit().await;
        self.client.shutdown().await;

        let mut child = self.child.lock().await;
        let mut waited = tokio::time::timeout(self.quit_timeout, child.wait()).await;
        if waited.is_err() {
            #[cfg(unix)]
            signal_process_group(&child, libc::SIGTERM);
            waited = tokio::time::timeout(self.kill_timeout / 2, child.wait()).await;
        }
        if waited.is_err() {
            #[cfg(unix)]
            signal_process_group(&child, libc::SIGKILL);
            let _ = child.start_kill();
            waited = tokio::time::timeout(self.kill_timeout / 2, child.wait()).await;
        }
        self.runtime.cleanup();
        match waited {
            Ok(status) => Ok(status?),
            Err(_) => Err(Error::PlayerDisconnected(
                "mpv did not exit after SIGKILL".into(),
            )),
        }
    }
}

#[cfg(unix)]
fn signal_process_group(child: &tokio::process::Child, signal: libc::c_int) {
    if let Some(pid) = child.id() {
        // SAFETY: `pid` leads the process group created by `process_group(0)`.
        unsafe {
            libc::kill(-(pid as libc::pid_t), signal);
        }
    }
}

impl Drop for PlayerSession {
    fn drop(&mut self) {
        let child = self.child.get_mut();
        if matches!(child.try_wait(), Ok(None)) {
            #[cfg(unix)]
            signal_process_group(child, libc::SIGKILL);
            let _ = child.start_kill();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn allowlists_mpv_errors_and_validates_loopback_urls() {
        assert_eq!(
            safe_mpv_error("property unavailable"),
            "property unavailable"
        );
        assert_eq!(safe_mpv_error("secret /tmp/token=abc"), "unknown error");

        assert!(validate_loopback_playback_url("http://127.0.0.1:43210/s1/master.m3u8").is_ok());
        assert!(validate_loopback_playback_url("https://127.0.0.1:43210/s1/master.m3u8").is_err());
        assert!(validate_loopback_playback_url("http://example.com:80/s1/master.m3u8").is_err());
        assert!(
            validate_loopback_playback_url("http://127.0.0.1:43210/s1/master.m3u8?token=abc")
                .is_err()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ipc_client_correlates_out_of_order_responses_and_enforces_1mib_cap() {
        use tokio::net::{UnixListener, UnixStream};

        let dir = tempdir().unwrap();
        let sock_path = dir.path().join("mock-mpv.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (r, mut w) = stream.into_split();
            let mut lines = BufReader::new(r).lines();

            // Read two commands, reply out of order (second first, then first)
            let line1 = lines.next_line().await.unwrap().unwrap();
            let line2 = lines.next_line().await.unwrap().unwrap();
            let v1: Value = serde_json::from_str(&line1).unwrap();
            let v2: Value = serde_json::from_str(&line2).unwrap();
            let id1 = v1["request_id"].as_i64().unwrap();
            let id2 = v2["request_id"].as_i64().unwrap();

            // Reply to #2 with an allowlisted error
            let r2 = json!({ "request_id": id2, "error": "property unavailable" });
            w.write_all(format!("{r2}\n").as_bytes()).await.unwrap();
            // Reply to #1 with success
            let r1 = json!({ "request_id": id1, "error": "success", "data": true });
            w.write_all(format!("{r1}\n").as_bytes()).await.unwrap();

            // Emit an end-file event with 401 file_error (must be sanitized)
            let ev = json!({ "event": "end-file", "reason": "error", "file_error": "HTTP 401 token=secret" });
            w.write_all(format!("{ev}\n").as_bytes()).await.unwrap();

            // Wait for 3rd command, then send an oversized >1 MiB frame to trigger disconnect
            let _ = lines.next_line().await.unwrap();
            let huge = "a".repeat(MAX_IPC_FRAME_BYTES + 64);
            let _ = w.write_all(format!("{huge}\n").as_bytes()).await;
            let _ = w.flush().await;
        });

        let stream = UnixStream::connect(&sock_path).await.unwrap();
        let (r, w) = stream.into_split();
        let client = Arc::new(IpcClient::from_io(r, w, Duration::from_secs(2)));

        let c1 = client.clone();
        let c2 = client.clone();
        let f1 = tokio::spawn(async move { c1.pause(true).await });
        let f2 = tokio::spawn(async move { c2.set_speed(1.5).await });

        let (res1, res2) = tokio::join!(f1, f2);
        res1.unwrap().unwrap();
        let err2 = res2.unwrap().unwrap_err();
        assert!(matches!(
            err2,
            Error::PlayerCommandFailed("property unavailable")
        ));

        let ev = client.next_event().await.unwrap();
        assert_eq!(ev.event, "end-file");
        assert_eq!(ev.auth_error, Some(true));

        // Oversized frame disconnects pending command
        let disc = client.set_volume(80.0).await.unwrap_err();
        assert!(matches!(disc, Error::PlayerDisconnected(_)));

        server.await.unwrap();
    }

    /// Fake mpv peer: replies `success` to every command whose name is not in `silent`.
    fn spawn_fake_peer(
        peer: tokio::io::DuplexStream,
        silent: &'static [&'static str],
    ) -> tokio::task::JoinHandle<Vec<String>> {
        tokio::spawn(async move {
            let (r, mut w) = tokio::io::split(peer);
            let mut lines = BufReader::new(r).lines();
            let mut seen = Vec::new();
            while let Ok(Some(line)) = lines.next_line().await {
                let v: Value = serde_json::from_str(&line).unwrap();
                let name = v["command"][0].as_str().unwrap().to_string();
                if !silent.contains(&name.as_str()) {
                    let reply =
                        json!({ "request_id": v["request_id"], "error": "success", "data": 1 });
                    if w.write_all(format!("{reply}\n").as_bytes()).await.is_err() {
                        break;
                    }
                }
                seen.push(name);
            }
            seen
        })
    }

    fn duplex_client(command_timeout: Duration) -> (IpcClient, tokio::io::DuplexStream) {
        let (ours, peer) = tokio::io::duplex(64 * 1024);
        let (r, w) = tokio::io::split(ours);
        (IpcClient::from_io(r, w, command_timeout), peer)
    }

    #[tokio::test]
    async fn cancelled_commands_release_their_pending_slots() {
        let (mut client, peer) = duplex_client(Duration::from_secs(5));
        client.max_pending = 2;
        let _peer = spawn_fake_peer(peer, &["set_property"]);

        for _ in 0..2 {
            let cancelled =
                tokio::time::timeout(Duration::from_millis(50), client.pause(true)).await;
            assert!(
                cancelled.is_err(),
                "the fake peer never answers set_property"
            );
        }
        let reply = client.command("get_property", vec![json!("volume")]).await;
        assert_eq!(reply.unwrap(), json!(1));
    }

    #[tokio::test]
    async fn reply_timeout_disconnects_so_later_commands_fail_fast() {
        let (client, peer) = duplex_client(Duration::from_millis(100));
        let peer = spawn_fake_peer(peer, &["set_property"]);

        let first = client.pause(true).await.unwrap_err();
        assert!(matches!(first, Error::PlayerDisconnected(_)));
        let second = client
            .command("get_property", vec![json!("volume")])
            .await
            .unwrap_err();
        match second {
            Error::PlayerDisconnected(reason) => assert_eq!(
                reason,
                "timed out waiting for player command \"set_property\""
            ),
            other => panic!("unexpected {other:?}"),
        }
        client.shutdown().await;
        drop(client);
        assert_eq!(peer.await.unwrap(), ["set_property"]);
    }

    #[tokio::test]
    async fn write_failure_disconnects_without_touching_the_socket_again() {
        use std::pin::Pin;
        use std::sync::atomic::AtomicUsize;
        use std::task::{Context, Poll};

        struct BrokenWriter(Arc<AtomicUsize>);
        impl AsyncWrite for BrokenWriter {
            fn poll_write(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
                _: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()))
            }
            fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_shutdown(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        let writes = Arc::new(AtomicUsize::new(0));
        let (reader, _peer) = tokio::io::duplex(1024);
        let client =
            IpcClient::from_io(reader, BrokenWriter(writes.clone()), Duration::from_secs(5));
        for _ in 0..2 {
            let err = client.pause(true).await.unwrap_err();
            assert!(matches!(err, Error::PlayerDisconnected(_)));
        }
        assert_eq!(writes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn command_cancelled_mid_write_disconnects_the_client() {
        let (reader, _reader_peer) = tokio::io::duplex(1024);
        let (writer, _unread_peer) = tokio::io::duplex(1);
        let client = IpcClient::from_io(reader, writer, Duration::from_secs(5));

        let cancelled = tokio::time::timeout(Duration::from_millis(50), client.pause(true)).await;
        assert!(cancelled.is_err());
        let next = tokio::time::timeout(Duration::from_secs(1), client.pause(false))
            .await
            .expect("a client with a torn frame must fail fast");
        assert!(matches!(next, Err(Error::PlayerDisconnected(_))));
    }

    #[test]
    fn auth_failure_needs_an_http_status_word() {
        for raw in [
            "HTTP 401 token=secret",
            "HTTP error 403 Forbidden",
            "Server returned 401 Unauthorized (authorization failed)",
            "Server returned 403 Forbidden (access denied)",
            "HTTP/1.1 403 Forbidden",
            "status: 401",
        ] {
            assert!(is_http_auth_failure(raw), "{raw}");
        }
        for raw in [
            "loading failed",
            "/tmp/s401/master.m3u8: loading failed",
            "segment 4013 missing",
            "error 4031",
            "token=403abc",
            "401",
            "HTTP 404 Not Found",
        ] {
            assert!(!is_http_auth_failure(raw), "{raw}");
        }
    }

    #[tokio::test]
    async fn end_file_auth_flag_ignores_status_digits_inside_other_text() {
        let (client, peer) = duplex_client(Duration::from_secs(1));
        let (_r, mut w) = tokio::io::split(peer);
        for file_error in [
            "/tmp/s401/master.m3u8: loading failed",
            "HTTP error 403 Forbidden",
        ] {
            let ev = json!({ "event": "end-file", "reason": "error", "file_error": file_error });
            w.write_all(format!("{ev}\n").as_bytes()).await.unwrap();
        }
        assert_eq!(client.next_event().await.unwrap().auth_error, None);
        assert_eq!(client.next_event().await.unwrap().auth_error, Some(true));
    }

    #[cfg(unix)]
    fn session_running(script: &str, quit_timeout: Duration) -> (PlayerSession, tempfile::TempDir) {
        let dir = tempdir().unwrap();
        let (ours, peer) = tokio::io::duplex(1024);
        drop(peer);
        let (r, w) = tokio::io::split(ours);
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", script]).process_group(0).kill_on_drop(true);
        let session = PlayerSession {
            client: IpcClient::from_io(r, w, Duration::from_secs(1)),
            child: Mutex::new(cmd.spawn().unwrap()),
            runtime: ReservedRuntime {
                dir: dir.path().to_path_buf(),
                socket_path: dir.path().join("sock"),
                owns_dir: false,
            },
            quit_timeout,
            kill_timeout: Duration::from_millis(400),
        };
        (session, dir)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn close_returns_the_mpv_exit_status() {
        use std::os::unix::process::ExitStatusExt;

        let (clean, _d1) = session_running("exit 0", Duration::from_secs(2));
        assert!(clean.close().await.unwrap().success());

        let (failed, _d2) = session_running("exit 3", Duration::from_secs(2));
        assert_eq!(failed.close().await.unwrap().code(), Some(3));

        let (hung, _d3) = session_running("exec sleep 30", Duration::from_millis(50));
        assert_eq!(hung.close().await.unwrap().signal(), Some(libc::SIGTERM));

        let (stubborn, _d4) = session_running(
            "trap '' TERM; while :; do sleep 1; done",
            Duration::from_millis(50),
        );
        assert_eq!(
            stubborn.close().await.unwrap().signal(),
            Some(libc::SIGKILL)
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cancelled_start_kills_mpv_and_removes_its_socket_dir() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let fake = dir.path().join("fake-mpv");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\necho $$ > {}\nexec sleep 30\n",
                pid_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();
        let runtime_base = dir.path().join("rt");
        std::fs::create_dir(&runtime_base).unwrap();
        std::fs::set_permissions(&runtime_base, std::fs::Permissions::from_mode(0o700)).unwrap();

        let opts = PlayerOptions {
            mpv_bin: fake,
            runtime_base: Some(runtime_base.clone()),
            connect_timeout: Duration::from_secs(20),
            ..PlayerOptions::default()
        };
        let attempt =
            tokio::time::timeout(Duration::from_secs(1), PlayerSession::start(opts)).await;
        assert!(attempt.is_err());

        let pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let mut gone = false;
        for _ in 0..100 {
            let state = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok();
            if state.is_none_or(|s| s.split_whitespace().nth(2) == Some("Z")) {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(gone, "mpv {pid} survived a cancelled start");
        assert_eq!(std::fs::read_dir(&runtime_base).unwrap().count(), 0);
    }
}
