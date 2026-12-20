//! Rust CLI library boundary powered by `impartus-core`.

pub mod help;
pub mod json_envelope;
mod progress;
#[cfg(feature = "server")]
pub mod server;

use chrono::Utc;
use clap::{Parser, Subcommand};
use impartus_core::Config;
use impartus_core::artifact::{Identity, Manifest, Producer};
use impartus_core::client::ImpartusClient;
use impartus_core::config::{
    WatchTarget, default_library_path, default_state_dir, default_stream_progress_path,
    parse_go_duration, resolve_default_config_path,
};
use impartus_core::doctor::{DoctorOptions, run_doctor};
use impartus_core::events::{Event, EventLecture, EventType, EventWriter, scrub_text};
use impartus_core::library::{Library, VerifyOptions};
use impartus_core::models::{Lecture, select_for_download, select_for_download_ttid_in_scope};
use impartus_core::player::{PlayerEvent, PlayerOptions, PlayerSession};
use impartus_core::selection::{AudioFormat, Quality, View};
use impartus_core::stream::{AudioStreamMode, PlaybackStream, StreamOptions, StreamProgressStore};
use impartus_core::watch::{CycleResult, WatchOptions, run_watch};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use tokio::sync::watch as tokio_watch;

use crate::help::{
    HelpResolution, render_command_human, render_root_human, resolve_help, root_capability,
};
use crate::json_envelope::{JsonEnvelope, strip_global_json_flag};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliOutcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CliOutcome {
    fn ok_stdout(stdout: String) -> Self {
        Self {
            exit_code: 0,
            stdout,
            stderr: String::new(),
        }
    }

    fn err_stderr(exit_code: i32, stderr: String) -> Self {
        Self {
            exit_code,
            stdout: String::new(),
            stderr,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct VersionPayload {
    name: &'static str,
    version: &'static str,
    build_date: &'static str,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DownloadResult {
    status: &'static str,
    output_paths: Vec<String>,
    lecture_count: usize,
    #[serde(skip_serializing_if = "is_zero")]
    filtered_count: usize,
    #[serde(skip_serializing_if = "is_zero")]
    total_lectures: usize,
    artifacts: Vec<Manifest>,
    library_recorded: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    outcomes: Vec<LectureOutcome>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct LectureOutcome {
    ttid: i64,
    artifact_id: String,
    outcome: &'static str,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    paths: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    reason: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WatchResult {
    status: &'static str,
    cycle: CycleResult,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// Target for `--events` NDJSON. `Buffered` preserves `run()`'s captured-stream
/// contract; `Streamed` delivers each line to the caller as it is emitted so
/// long-running commands (watch) never retain an unbounded event log.
enum EventSink<W: Write> {
    Buffered(Vec<u8>),
    Streamed(W),
}

impl<W: Write> Write for EventSink<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Buffered(buffer) => buffer.write(buf),
            Self::Streamed(sink) => sink.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Buffered(buffer) => buffer.flush(),
            Self::Streamed(sink) => sink.flush(),
        }
    }
}

fn event_writer_for<W: Write + Send>(
    enabled: bool,
    stream: &mut Option<W>,
) -> Option<EventWriter<EventSink<W>>> {
    if !enabled {
        return None;
    }
    let sink = match stream.take() {
        Some(sink) => EventSink::Streamed(sink),
        None => EventSink::Buffered(Vec::new()),
    };
    Some(EventWriter::new(sink))
}

/// Consumes the writer and returns buffered NDJSON; streamed events were
/// already delivered, so their text must not be repeated by the caller.
fn finish_event_stream<W: Write>(writer: EventWriter<EventSink<W>>) -> String {
    match writer.into_inner() {
        Ok(EventSink::Buffered(buffer)) => String::from_utf8(buffer).unwrap_or_default(),
        Ok(EventSink::Streamed(_)) | Err(_) => String::new(),
    }
}

fn record_event_error(
    result: impartus_core::error::Result<()>,
    delivery_error: &mut Option<String>,
) {
    if let Err(e) = result
        && delivery_error.is_none()
    {
        *delivery_error = Some(scrub_text(&e.to_string()));
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "impartus",
    disable_help_flag = true,
    disable_help_subcommand = true,
    disable_version_flag = true
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    Version,
    Courses {
        #[arg(long = "config-path")]
        config_path: Option<PathBuf>,
    },
    Lectures {
        #[arg(short = 's', long = "subject")]
        subject: i64,
        #[arg(short = 'S', long = "session")]
        session: i64,
        #[arg(long = "config-path")]
        config_path: Option<PathBuf>,
    },
    Download {
        #[arg(short = 's', long = "subject")]
        subject: i64,
        #[arg(short = 'S', long = "session")]
        session: i64,
        #[arg(long = "ttid")]
        ttid: Option<i64>,
        #[arg(long = "start")]
        start: Option<usize>,
        #[arg(long = "end")]
        end: Option<usize>,
        #[arg(long = "quality")]
        quality: Option<String>,
        #[arg(long = "views")]
        views: Option<String>,
        #[arg(long = "audio-only", num_args = 0..=1, require_equals = true, default_missing_value = "true")]
        audio_only: Option<bool>,
        #[arg(long = "format")]
        format: Option<String>,
        #[arg(short = 'o', long = "output")]
        output: Option<PathBuf>,
        #[arg(long = "skip-no-audio")]
        skip_no_audio: bool,
        #[arg(long = "include-noaudio")]
        include_noaudio: bool,
        #[arg(long = "events")]
        events: bool,
        #[arg(long = "reuse-verified")]
        reuse_verified: bool,
        #[arg(long = "library-path")]
        library_path: Option<PathBuf>,
        #[arg(long = "config-path")]
        config_path: Option<PathBuf>,
    },
    Watch {
        #[arg(short = 's', long = "subject")]
        subject: Option<i64>,
        #[arg(short = 'S', long = "session")]
        session: Option<i64>,
        #[arg(long = "interval")]
        interval: Option<String>,
        #[arg(short = 'o', long = "output")]
        output: Option<PathBuf>,
        #[arg(long = "once")]
        once: bool,
        #[arg(long = "dry-run")]
        dry_run: bool,
        #[arg(long = "events")]
        events: bool,
        #[arg(long = "force")]
        force: bool,
        #[arg(long = "library-path")]
        library_path: Option<PathBuf>,
        #[arg(long = "config-path")]
        config_path: Option<PathBuf>,
    },
    Play {
        #[arg(short = 's', long = "subject")]
        subject: Option<i64>,
        #[arg(short = 'S', long = "session")]
        session: Option<i64>,
        #[arg(long = "start")]
        start: Option<usize>,
        #[arg(long = "end")]
        end: Option<usize>,
        #[arg(short = 'l', long = "lecture")]
        lecture: Option<usize>,
        #[arg(long = "ttid")]
        ttid: Option<i64>,
        #[arg(long = "quality")]
        quality: Option<String>,
        #[arg(long = "views")]
        views: Option<String>,
        #[arg(long = "skip-no-audio")]
        skip_no_audio: bool,
        #[arg(long = "include-noaudio")]
        include_noaudio: bool,
        #[arg(long = "mpv-mode")]
        mpv_mode: Option<String>,
        #[arg(long = "library-path")]
        library_path: Option<PathBuf>,
        #[arg(long = "config-path")]
        config_path: Option<PathBuf>,
    },
    Doctor {
        #[arg(long = "config-path")]
        config_path: Option<PathBuf>,
        #[arg(long = "token-path")]
        token_path: Option<PathBuf>,
        #[arg(long = "state-dir")]
        state_dir: Option<PathBuf>,
        #[arg(long = "library-path")]
        library_path: Option<PathBuf>,
        #[arg(long = "legacy-mpv-mode")]
        legacy_mpv_mode: bool,
    },
    Library {
        #[command(subcommand)]
        action: LibraryAction,
    },
    Serve {
        #[arg(long = "port", default_value_t = 8080)]
        port: u16,
        #[arg(long = "library-path")]
        library_path: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
enum LibraryAction {
    List {
        #[arg(long = "library-path")]
        library_path: Option<PathBuf>,
    },
    Show {
        artifact_id: String,
        #[arg(long = "library-path")]
        library_path: Option<PathBuf>,
    },
    Verify {
        artifact_id: Option<String>,
        #[arg(long = "hash")]
        hash: bool,
        #[arg(long = "container")]
        container: bool,
        #[arg(long = "latest")]
        latest: bool,
        #[arg(long = "library-path")]
        library_path: Option<PathBuf>,
    },
}

fn emit_json<T: Serialize>(env: &JsonEnvelope<T>) -> String {
    let mut s = serde_json::to_string_pretty(env).unwrap_or_else(|_| "{}".into());
    s.push('\n');
    s
}

fn default_producer() -> Producer {
    Producer {
        name: "impartus-cli".into(),
        version: impartus_core::VERSION.into(),
    }
}

async fn connect_and_login(cfg: &Config) -> Result<ImpartusClient, String> {
    let client = ImpartusClient::from_config(cfg).map_err(|e| e.to_string())?;
    client.login(cfg).await.map_err(|e| e.to_string())?;
    Ok(client)
}

fn unique_institute_scope(institutes: &HashSet<i64>) -> Result<i64, String> {
    if institutes.len() > 1 {
        return Err("ambiguous institute scope for selected lectures".into());
    }
    Ok(institutes.iter().next().copied().unwrap_or(0))
}

/// Validates the selected subject/session against positive upstream values,
/// then fills omitted institute scope from the unambiguous selection or the
/// matching course-catalog entry.
async fn resolve_lecture_scope(
    client: &ImpartusClient,
    lectures: &mut [Lecture],
    subject_id: i64,
    session_id: i64,
) -> Result<(), String> {
    let mut known_institutes = HashSet::new();
    let mut missing_institute = false;
    for lec in lectures.iter() {
        if lec.subject_id > 0 && lec.subject_id != subject_id {
            return Err(format!("subject scope mismatch for lecture {}", lec.ttid));
        }
        if lec.session_id > 0 && lec.session_id != session_id {
            return Err(format!("session scope mismatch for lecture {}", lec.ttid));
        }
        if lec.institute_id > 0 {
            known_institutes.insert(lec.institute_id);
        } else {
            missing_institute = true;
        }
    }
    let mut institute_id = unique_institute_scope(&known_institutes)?;
    if missing_institute && institute_id == 0 {
        let courses = client
            .get_courses()
            .await
            .map_err(|e| format!("resolve missing institute scope from course catalog: {e}"))?;
        let mut catalog_institutes = HashSet::new();
        for course in &courses {
            if course.subject_id == subject_id
                && course.session_id == session_id
                && course.institute_id > 0
            {
                catalog_institutes.insert(course.institute_id);
            }
        }
        institute_id = unique_institute_scope(&catalog_institutes)?;
    }
    if missing_institute && institute_id == 0 {
        return Err(format!(
            "cannot resolve institute scope for subject={subject_id} session={session_id}"
        ));
    }
    for lec in lectures.iter_mut() {
        lec.subject_id = subject_id;
        lec.session_id = session_id;
        if lec.institute_id == 0 {
            lec.institute_id = institute_id;
        }
    }
    Ok(())
}

fn doctor_paths(
    config: Option<PathBuf>,
    token: Option<PathBuf>,
) -> Result<(PathBuf, PathBuf), String> {
    let path = config.clone().unwrap_or_else(resolve_default_config_path);
    // A missing default config can still use environment settings. A malformed
    // or unreadable file cannot safely tell us which cache to inspect.
    if std::fs::symlink_metadata(&path).is_ok_and(|meta| !meta.is_file()) {
        return Err(format!("config is not a regular file: {}", path.display()));
    }
    let cfg = Config::load_for_gui(config.as_deref()).map_err(|err| {
        // Neither serde nor the field validators are safe to echo verbatim.
        let detail = match err {
            impartus_core::Error::Json(e) => format!(
                "invalid JSON or field type at line {}, column {}",
                e.line(),
                e.column()
            ),
            impartus_core::Error::Io(e) => format!("could not read file: {}", e.kind()),
            _ => "settings or environment overrides failed validation".to_string(),
        };
        format!("invalid config {}: {detail}", path.display())
    })?;
    Ok((path, token.unwrap_or(cfg.token_cache_path)))
}

fn spawn_ctrl_c_watcher() -> io::Result<tokio_watch::Receiver<bool>> {
    #[cfg(unix)]
    let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    #[cfg(windows)]
    let mut signal = tokio::signal::windows::ctrl_c()?;
    let (tx, rx) = tokio_watch::channel(false);
    tokio::spawn(async move {
        tokio::select! {
            Some(()) = signal.recv() => { let _ = tx.send(true); }
            _ = tx.closed() => {}
        }
    });
    Ok(rx)
}

/// Executes the CLI with `args` (excluding argv[0]) and returns structured exit code + streams.
/// `--events` output is buffered into `CliOutcome::stdout` for programmatic callers.
pub async fn run(raw_args: &[String]) -> CliOutcome {
    run_with_event_stream(raw_args, None::<io::Sink>).await
}

/// Executes the CLI, delivering `--events` NDJSON synchronously to `sink`
/// instead of buffering it. Non-event commands ignore `sink`; event output is
/// not repeated in `CliOutcome::stdout`.
pub async fn run_streaming<W: Write + Send>(raw_args: &[String], sink: W) -> CliOutcome {
    run_with_event_stream(raw_args, Some(sink)).await
}

async fn run_with_event_stream<W: Write + Send>(
    raw_args: &[String],
    mut event_stream: Option<W>,
) -> CliOutcome {
    let (mut args, json_mode) = strip_global_json_flag(raw_args);
    if matches!(args.as_slice(), [flag] if flag == "--version" || flag == "-v") {
        args = vec!["version".to_string()];
    }

    // No-arg behavior: `--json` emits root capability envelope; bare invocation prints help to stderr and exits 2.
    if args.is_empty() {
        if json_mode {
            let env = JsonEnvelope::success("help", root_capability());
            return CliOutcome::ok_stdout(emit_json(&env));
        }
        return CliOutcome::err_stderr(2, render_root_human());
    }

    // `tui` was removed; the desktop app is gui/impartus-gui.
    if args[0] == "tui" {
        let msg =
            "terminal UI (tui) has been removed; use CLI commands or the separate Rune desktop GUI";
        if json_mode {
            let env = JsonEnvelope::error("tui", msg);
            return CliOutcome::err_stderr(2, emit_json(&env));
        }
        return CliOutcome::err_stderr(2, format!("error: {msg}\n"));
    }

    // Static help resolution before clap dispatch.
    match resolve_help(&args) {
        HelpResolution::None => {}
        HelpResolution::Root => {
            if json_mode {
                let env = JsonEnvelope::success("help", root_capability());
                return CliOutcome::ok_stdout(emit_json(&env));
            }
            return CliOutcome::ok_stdout(render_root_human());
        }
        HelpResolution::Command(payload) => {
            if json_mode {
                let env = JsonEnvelope::success(payload.command, payload);
                return CliOutcome::ok_stdout(emit_json(&env));
            }
            return CliOutcome::ok_stdout(render_command_human(&payload));
        }
        HelpResolution::Error(msg) => {
            if json_mode {
                let env = JsonEnvelope::error("help", &msg);
                return CliOutcome::err_stderr(1, emit_json(&env));
            }
            return CliOutcome::err_stderr(1, format!("error: {msg}\n"));
        }
    }

    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push("impartus".to_string());
    argv.extend(args.iter().cloned());

    let parsed = match Cli::try_parse_from(&argv) {
        Ok(c) => c,
        Err(e) => {
            let cmd = args.first().map(String::as_str).unwrap_or("cli");
            let msg = e.to_string();
            if json_mode {
                let env = JsonEnvelope::error(cmd, msg.trim());
                return CliOutcome::err_stderr(1, emit_json(&env));
            }
            return CliOutcome::err_stderr(1, format!("{msg}\n"));
        }
    };

    match parsed.command {
        Commands::Version => {
            let payload = VersionPayload {
                name: "impartus",
                version: impartus_core::VERSION,
                build_date: option_env!("IMPARTUS_BUILD_DATE").unwrap_or("unknown"),
            };
            if json_mode {
                let env = JsonEnvelope::success("version", payload);
                CliOutcome::ok_stdout(emit_json(&env))
            } else {
                CliOutcome::ok_stdout(format!(
                    "{0} {1} ({2})\nVersion: {1}\n",
                    payload.name, payload.version, payload.build_date
                ))
            }
        }

        Commands::Courses { config_path } => {
            let cfg = match Config::load(config_path.as_deref()) {
                Ok(c) => c,
                Err(e) => return format_err("courses", json_mode, 1, &e.to_string()),
            };
            let client = match connect_and_login(&cfg).await {
                Ok(c) => c,
                Err(e) => return format_err("courses", json_mode, 1, &e),
            };
            match client.get_courses().await {
                Ok(courses) => {
                    if json_mode {
                        let env = JsonEnvelope::success("courses", courses);
                        CliOutcome::ok_stdout(emit_json(&env))
                    } else {
                        let mut out = String::new();
                        for c in courses {
                            out.push_str(&format!(
                                "{} (subject={}, session={})\n",
                                c.subject_name, c.subject_id, c.session_id
                            ));
                        }
                        CliOutcome::ok_stdout(out)
                    }
                }
                Err(e) => format_err("courses", json_mode, 1, &e.to_string()),
            }
        }

        Commands::Lectures {
            subject,
            session,
            config_path,
        } => {
            if subject <= 0 || session <= 0 {
                return format_err(
                    "lectures",
                    json_mode,
                    1,
                    "lectures requires positive --subject/-s and --session/-S values",
                );
            }
            let cfg = match Config::load(config_path.as_deref()) {
                Ok(c) => c,
                Err(e) => return format_err("lectures", json_mode, 1, &e.to_string()),
            };
            let client = match connect_and_login(&cfg).await {
                Ok(c) => c,
                Err(e) => return format_err("lectures", json_mode, 1, &e),
            };
            match client.get_lectures(subject, session).await {
                Ok(lectures) => {
                    if json_mode {
                        let env = JsonEnvelope::success("lectures", lectures);
                        CliOutcome::ok_stdout(emit_json(&env))
                    } else {
                        let mut out = String::new();
                        for l in lectures {
                            out.push_str(&format!("#{} [ttid={}] {}\n", l.seq_no, l.ttid, l.topic));
                        }
                        CliOutcome::ok_stdout(out)
                    }
                }
                Err(e) => format_err("lectures", json_mode, 1, &e.to_string()),
            }
        }

        Commands::Download {
            subject,
            session,
            ttid,
            start,
            end,
            quality,
            views,
            audio_only,
            format,
            output,
            skip_no_audio,
            include_noaudio,
            events,
            reuse_verified,
            library_path,
            config_path,
        } => {
            if json_mode && events {
                return format_err(
                    "download",
                    json_mode,
                    1,
                    "cannot combine --json and --events",
                );
            }
            if subject <= 0 || session <= 0 {
                return format_err(
                    "download",
                    json_mode,
                    1,
                    "download requires positive --subject/-s and --session/-S values",
                );
            }
            if ttid.is_some() && (start.is_some() || end.is_some()) {
                return format_err(
                    "download",
                    json_mode,
                    1,
                    "cannot combine --ttid with --start or --end",
                );
            }
            if matches!(ttid, Some(id) if id <= 0) {
                return format_err(
                    "download",
                    json_mode,
                    1,
                    "--ttid must be a positive integer",
                );
            }
            if matches!(start, Some(0)) || matches!(end, Some(0)) {
                return format_err(
                    "download",
                    json_mode,
                    1,
                    "--start and --end must be positive 1-based indices",
                );
            }

            let mut cfg = match Config::load(config_path.as_deref()) {
                Ok(c) => c,
                Err(e) => return format_err("download", json_mode, 1, &e.to_string()),
            };
            if let Some(q) = quality {
                cfg.quality = q;
            }
            if let Some(v) = views {
                cfg.views = v;
            }
            if let Some(value) = audio_only {
                cfg.audio_only = value;
            }
            if let Some(f) = format {
                cfg.audio_format = f;
            }
            if let Some(out_dir) = output {
                cfg.download_location = out_dir;
            }
            if skip_no_audio {
                cfg.skip_no_audio = true;
            }
            if include_noaudio {
                cfg.skip_no_audio = false;
            }
            cfg.apply_defaults();
            if let Err(e) = cfg.validate() {
                return format_err("download", json_mode, 1, &e.to_string());
            }

            let parsed_quality: Quality = match cfg.parsed_quality() {
                Ok(q) => q,
                Err(e) => return format_err("download", json_mode, 1, &e.to_string()),
            };
            let parsed_views: View = match cfg.parsed_view() {
                Ok(v) => v,
                Err(e) => return format_err("download", json_mode, 1, &e.to_string()),
            };
            let parsed_audio_format: Option<AudioFormat> = if cfg.audio_only {
                match cfg.parsed_audio_format() {
                    Ok(f) => Some(f),
                    Err(e) => return format_err("download", json_mode, 1, &e.to_string()),
                }
            } else {
                None
            };

            let client = match connect_and_login(&cfg).await {
                Ok(c) => c,
                Err(e) => return format_err("download", json_mode, 1, &e),
            };
            let lectures = match client.get_lectures(subject, session).await {
                Ok(l) => l,
                Err(e) => return format_err("download", json_mode, 1, &e.to_string()),
            };

            let (mut selected, filtered_count) = if let Some(target_ttid) = ttid {
                match select_for_download_ttid_in_scope(
                    &lectures,
                    target_ttid,
                    subject,
                    session,
                    cfg.skip_no_audio,
                ) {
                    Ok(one) => (vec![one], 0),
                    Err(e) => return format_err("download", json_mode, 1, &e.to_string()),
                }
            } else {
                match select_for_download(&lectures, start, end, cfg.skip_no_audio) {
                    Ok(res) => res,
                    Err(e) => return format_err("download", json_mode, 1, &e.to_string()),
                }
            };
            if let Err(e) = resolve_lecture_scope(&client, &mut selected, subject, session).await {
                return format_err("download", json_mode, 1, &e);
            }
            let total_lectures = selected.len() + filtered_count;

            let db_path = library_path.unwrap_or_else(default_library_path);
            let mut lib_opt = Library::open(&db_path).ok();
            let mut warnings: Vec<String> = Vec::new();
            let mut library_recorded = true;
            let mut output_paths: Vec<String> = Vec::new();
            let mut artifacts: Vec<Manifest> = Vec::new();
            let mut outcomes: Vec<LectureOutcome> = Vec::new();
            let job_id = format!("job-dl-{}", Utc::now().timestamp_millis());
            let mut event_writer = event_writer_for(events, &mut event_stream);
            let mut delivery_error: Option<String> = None;

            if let Some(w) = event_writer.as_mut() {
                let mut ev = Event::new(EventType::JobStarted, &job_id, "download");
                ev.status = "running".into();
                record_event_error(w.emit(ev), &mut delivery_error);
            }

            let mut first_err: Option<String> = None;
            let mut to_download: Vec<(&Lecture, String)> = Vec::with_capacity(selected.len());
            for lec in &selected {
                let identity = Identity {
                    institute_id: lec.institute_id,
                    subject_id: lec.subject_id,
                    session_id: lec.session_id,
                    ttid: lec.ttid,
                    audio_only: cfg.audio_only,
                    views: parsed_views,
                    quality: parsed_quality,
                    audio_format: parsed_audio_format,
                };
                let aid = identity.artifact_id().unwrap_or_default();

                if reuse_verified
                    && !aid.is_empty()
                    && let Some(lib) = lib_opt.as_mut()
                    && let Ok(Some(existing)) = lib.get_manifest(&aid)
                {
                    let ok = lib
                        .verify(
                            &aid,
                            VerifyOptions {
                                hash: true,
                                container: true,
                                latest_materialization: true,
                            },
                        )
                        .map(|v| v.ok)
                        .unwrap_or(false);
                    if ok {
                        let paths: Vec<String> =
                            existing.files.iter().map(|f| f.path.clone()).collect();
                        if let Some(w) = event_writer.as_mut() {
                            let lecture = EventLecture {
                                ttid: lec.ttid,
                                seq_no: lec.seq_no,
                                topic: lec.topic.clone(),
                            };
                            let mut ev = Event::new(EventType::LectureStarted, &job_id, "download");
                            ev.artifact_id = aid.clone();
                            ev.lecture = Some(lecture.clone());
                            record_event_error(w.emit(ev), &mut delivery_error);
                            let mut ev =
                                Event::new(EventType::LectureCompleted, &job_id, "download");
                            ev.artifact_id = aid.clone();
                            ev.lecture = Some(lecture);
                            ev.artifact = Some(existing.clone());
                            ev.outputs = paths.clone();
                            ev.details = Some(serde_json::json!({"stage": "artifact_reused"}));
                            record_event_error(w.emit(ev), &mut delivery_error);
                        }
                        output_paths.extend(paths.clone());
                        outcomes.push(LectureOutcome {
                            ttid: lec.ttid,
                            artifact_id: aid,
                            outcome: "reused",
                            paths,
                            reason: "verified in local library".into(),
                        });
                        artifacts.push(existing);
                        continue;
                    }
                }
                to_download.push((lec, aid));
            }

            for (lec, aid) in to_download {
                if let Some(w) = event_writer.as_mut() {
                    let mut ev = Event::new(EventType::LectureStarted, &job_id, "download");
                    ev.artifact_id = aid.clone();
                    ev.lecture = Some(EventLecture {
                        ttid: lec.ttid,
                        seq_no: lec.seq_no,
                        topic: lec.topic.clone(),
                    });
                    record_event_error(w.emit(ev), &mut delivery_error);
                }

                match progress::download(&client, &cfg, lec, !json_mode && !events).await {
                    Ok(done) => {
                        let paths: Vec<String> =
                            done.manifest.files.iter().map(|f| f.path.clone()).collect();
                        output_paths.extend(paths.clone());
                        let library_failure = match lib_opt.as_mut() {
                            Some(lib) => lib.record_manifest(&done.manifest).err().map(|e| {
                                format!(
                                    "download completed but local library was not updated: {}",
                                    scrub_text(&e.to_string())
                                )
                            }),
                            None => Some(
                                "download completed but local library could not be opened".into(),
                            ),
                        };
                        if let Some(failure) = library_failure {
                            library_recorded = false;
                            if event_writer.is_some() && first_err.is_none() {
                                first_err = Some(failure.clone());
                            }
                            warnings.push(failure);
                        }
                        if let Some(w) = event_writer.as_mut() {
                            let mut ev =
                                Event::new(EventType::LectureCompleted, &job_id, "download");
                            ev.artifact_id = done.manifest.artifact_id.clone();
                            ev.artifact = Some(done.manifest.clone());
                            ev.outputs = paths.clone();
                            record_event_error(w.emit(ev), &mut delivery_error);
                        }
                        outcomes.push(LectureOutcome {
                            ttid: lec.ttid,
                            artifact_id: done.manifest.artifact_id.clone(),
                            outcome: "downloaded",
                            paths,
                            reason: String::new(),
                        });
                        artifacts.push(done.manifest);
                    }
                    Err(e) => {
                        let scrubbed = scrub_text(&e.to_string());
                        if let Some(w) = event_writer.as_mut() {
                            let mut ev = Event::new(EventType::LectureFailed, &job_id, "download");
                            ev.artifact_id = aid.clone();
                            ev.error = scrubbed.clone();
                            record_event_error(w.emit(ev), &mut delivery_error);
                        }
                        outcomes.push(LectureOutcome {
                            ttid: lec.ttid,
                            artifact_id: aid,
                            outcome: "failed",
                            paths: Vec::new(),
                            reason: scrubbed.clone(),
                        });
                        if first_err.is_none() {
                            first_err = Some(scrubbed);
                        }
                    }
                }
            }

            if let Some(w) = event_writer {
                if first_err.is_none() && output_paths.iter().any(|path| scrub_text(path) != *path)
                {
                    first_err = Some("cannot report a redacted artifact path safely".into());
                }
                if let Some(err_msg) = &first_err {
                    record_event_error(
                        w.emit(Event::failure(&job_id, "download", err_msg, Utc::now())),
                        &mut delivery_error,
                    );
                } else {
                    let mut ev = Event::new(EventType::JobCompleted, &job_id, "download");
                    ev.status = "completed".into();
                    ev.artifacts = artifacts.clone();
                    ev.outputs = output_paths.clone();
                    record_event_error(w.emit(ev), &mut delivery_error);
                }
                let stream_text = finish_event_stream(w);
                if let Some(delivery) = delivery_error {
                    return CliOutcome::err_stderr(
                        1,
                        format!("error: failed to deliver download event: {delivery}\n"),
                    );
                }
                if first_err.is_some() {
                    return CliOutcome {
                        exit_code: 1,
                        stdout: stream_text,
                        stderr: String::new(),
                    };
                }
                return CliOutcome::ok_stdout(stream_text);
            }

            let result = DownloadResult {
                status: if first_err.is_some() {
                    "failed"
                } else {
                    "completed"
                },
                output_paths: output_paths.clone(),
                lecture_count: selected.len(),
                filtered_count,
                total_lectures,
                artifacts,
                library_recorded,
                outcomes,
            };

            if json_mode {
                if let Some(err_msg) = first_err {
                    let env = JsonEnvelope::error_with_data("download", result, &err_msg);
                    return CliOutcome::err_stderr(1, emit_json(&env));
                }
                let env = JsonEnvelope::success_with_warnings("download", result, warnings);
                return CliOutcome::ok_stdout(emit_json(&env));
            }

            if let Some(err_msg) = first_err {
                return format_err("download", false, 1, &err_msg);
            }
            let mut out = format!(
                "downloaded {} lecture(s), {} file(s)\n",
                result.lecture_count,
                output_paths.len()
            );
            for p in &output_paths {
                out.push_str(p);
                out.push('\n');
            }
            CliOutcome::ok_stdout(out)
        }

        Commands::Watch {
            subject,
            session,
            interval,
            output,
            once,
            dry_run,
            events,
            force,
            library_path,
            config_path,
        } => {
            if json_mode && events {
                return format_err("watch", json_mode, 1, "cannot combine --json and --events");
            }
            if subject.is_some() != session.is_some() {
                return format_err(
                    "watch",
                    json_mode,
                    1,
                    "--subject/-s and --session/-S must be provided together",
                );
            }
            if matches!(subject, Some(s) if s <= 0) || matches!(session, Some(s) if s <= 0) {
                return format_err(
                    "watch",
                    json_mode,
                    1,
                    "--subject/-s and --session/-S must be positive integers",
                );
            }

            let mut cfg = match Config::load(config_path.as_deref()) {
                Ok(c) => c,
                Err(e) => return format_err("watch", json_mode, 1, &e.to_string()),
            };
            if let (Some(sub), Some(ses)) = (subject, session) {
                cfg.watch.targets = vec![WatchTarget {
                    subject_id: sub,
                    session_id: ses,
                    label: String::new(),
                }];
            }
            if let Some(iv) = interval {
                cfg.watch.poll_interval = iv;
            }
            if let Some(out_dir) = output {
                cfg.download_location = out_dir;
            }
            cfg.watch.enabled = true;
            cfg.apply_defaults();
            if cfg.watch.targets.is_empty() {
                return format_err(
                    "watch",
                    json_mode,
                    1,
                    "watch requires --subject/-s and --session/-S, or watch.targets in config",
                );
            }
            if let Err(e) = cfg.validate() {
                return format_err("watch", json_mode, 1, &e.to_string());
            }
            let poll_interval = match parse_go_duration(&cfg.watch.poll_interval) {
                Ok(d) => d,
                Err(e) => return format_err("watch", json_mode, 1, &e.to_string()),
            };

            let client = match connect_and_login(&cfg).await {
                Ok(c) => c,
                Err(e) => return format_err("watch", json_mode, 1, &e),
            };

            let opts = WatchOptions {
                targets: cfg.watch.targets.clone(),
                once: once || dry_run || force || json_mode,
                dry_run,
                force,
                interval: poll_interval,
                max_lectures_per_cycle: cfg.watch.max_lectures_per_cycle,
                max_retries: cfg.watch.max_retries,
                library_path: library_path.unwrap_or_else(default_library_path),
                ffmpeg_bin: None,
                producer: default_producer(),
                job_id: format!("job-watch-{}", Utc::now().timestamp_millis()),
            };
            let cancel_rx = match spawn_ctrl_c_watcher() {
                Ok(rx) => rx,
                Err(e) => return format_err("watch", json_mode, 1, &e.to_string()),
            };
            let watch_job_id = opts.job_id.clone();
            let mut event_writer = event_writer_for(events, &mut event_stream);

            match run_watch(&cfg, &client, opts, event_writer.as_mut(), Some(cancel_rx)).await {
                Ok(cycle) => {
                    let (status, code, error) = if cycle.canceled {
                        ("canceled", 130, "watch canceled")
                    } else if cycle.failed > 0 {
                        ("failed", 1, "one or more watch lectures failed")
                    } else {
                        ("completed", 0, "")
                    };
                    if let Some(w) = event_writer {
                        return CliOutcome {
                            exit_code: code,
                            stdout: finish_event_stream(w),
                            stderr: String::new(),
                        };
                    }
                    let payload = WatchResult { status, cycle };
                    if json_mode {
                        if code != 0 {
                            let env = JsonEnvelope::error_with_data("watch", payload, error);
                            return CliOutcome::err_stderr(code, emit_json(&env));
                        }
                        let env = JsonEnvelope::success("watch", payload);
                        return CliOutcome::ok_stdout(emit_json(&env));
                    }
                    let summary = format!(
                        "watch: listed={} new={} skipped={} downloaded={} failed={}\n",
                        payload.cycle.listed,
                        payload.cycle.new,
                        payload.cycle.skipped,
                        payload.cycle.downloaded,
                        payload.cycle.failed
                    );
                    if code != 0 {
                        CliOutcome::err_stderr(code, summary)
                    } else {
                        CliOutcome::ok_stdout(summary)
                    }
                }
                Err(e) => {
                    if let Some(w) = event_writer {
                        let mut delivery_error = None;
                        if !w.terminal_emitted() {
                            record_event_error(
                                w.emit(Event::failure(
                                    &watch_job_id,
                                    "watch",
                                    &e.to_string(),
                                    Utc::now(),
                                )),
                                &mut delivery_error,
                            );
                        }
                        let stream_text = finish_event_stream(w);
                        if let Some(delivery) = delivery_error {
                            return CliOutcome::err_stderr(
                                1,
                                format!("error: failed to deliver watch event: {delivery}\n"),
                            );
                        }
                        return CliOutcome {
                            exit_code: 1,
                            stdout: stream_text,
                            stderr: String::new(),
                        };
                    }
                    format_err("watch", json_mode, 1, &e.to_string())
                }
            }
        }

        Commands::Play {
            subject,
            session,
            mut start,
            mut end,
            lecture,
            ttid,
            quality,
            views,
            skip_no_audio,
            include_noaudio,
            mpv_mode,
            library_path,
            config_path,
        } => {
            if json_mode {
                return format_err(
                    "play",
                    true,
                    1,
                    "play command is not supported in JSON mode",
                );
            }
            let (sub, ses) = match (subject, session) {
                (Some(s), Some(ses)) if s > 0 && ses > 0 => (s, ses),
                (Some(_), None) | (None, Some(_)) => {
                    return format_err(
                        "play",
                        false,
                        1,
                        "play requires both --subject/-s and --session/-S",
                    );
                }
                (Some(_), Some(_)) => {
                    return format_err(
                        "play",
                        false,
                        1,
                        "play requires positive --subject/-s and --session/-S values",
                    );
                }
                (None, None) => {
                    return format_err(
                        "play",
                        false,
                        1,
                        "play requires --subject/-s and --session/-S (or launch impartus-gui for interactive browsing)",
                    );
                }
            };
            if let Some(l) = lecture {
                if l == 0 {
                    return format_err("play", false, 1, "--lecture/-l must be positive");
                }
                if ttid.is_some() || start.is_some() || end.is_some() {
                    return format_err(
                        "play",
                        false,
                        1,
                        "cannot combine --lecture/-l with --ttid, --start, or --end",
                    );
                }
                start = Some(l);
                end = Some(l);
            }
            if ttid.is_some() && (start.is_some() || end.is_some()) {
                return format_err(
                    "play",
                    false,
                    1,
                    "cannot combine --ttid with --start or --end",
                );
            }
            let mode = mpv_mode.unwrap_or_else(|| {
                if cfg!(windows) {
                    "legacy".to_string()
                } else {
                    "ipc".to_string()
                }
            });
            if mode != "ipc" && mode != "legacy" {
                return format_err("play", false, 1, "--mpv-mode must be ipc or legacy");
            }

            let mut cfg = match Config::load(config_path.as_deref()) {
                Ok(c) => c,
                Err(e) => return format_err("play", false, 1, &e.to_string()),
            };
            if let Some(q) = quality {
                cfg.quality = q;
            }
            if let Some(v) = views {
                cfg.views = v;
            }
            if skip_no_audio {
                cfg.skip_no_audio = true;
            }
            if include_noaudio {
                cfg.skip_no_audio = false;
            }
            cfg.apply_defaults();
            if let Err(e) = cfg.validate() {
                return format_err("play", false, 1, &e.to_string());
            }
            let parsed_quality = match cfg.parsed_quality() {
                Ok(q) => q,
                Err(e) => return format_err("play", false, 1, &e.to_string()),
            };
            let parsed_views = match cfg.parsed_view() {
                Ok(v) => v,
                Err(e) => return format_err("play", false, 1, &e.to_string()),
            };

            let client = match connect_and_login(&cfg).await {
                Ok(c) => c,
                Err(e) => return format_err("play", false, 1, &e),
            };
            let lectures = match client.get_lectures(sub, ses).await {
                Ok(l) => l,
                Err(e) => return format_err("play", false, 1, &e.to_string()),
            };
            let selected = if let Some(target_ttid) = ttid {
                match select_for_download_ttid_in_scope(
                    &lectures,
                    target_ttid,
                    sub,
                    ses,
                    cfg.skip_no_audio,
                ) {
                    Ok(one) => vec![one],
                    Err(e) => return format_err("play", false, 1, &e.to_string()),
                }
            } else {
                match select_for_download(&lectures, start, end, cfg.skip_no_audio) {
                    Ok((list, _)) => list,
                    Err(e) => return format_err("play", false, 1, &e.to_string()),
                }
            };

            let db_path = library_path.unwrap_or_else(default_library_path);
            let mut progress_store = StreamProgressStore::load(default_stream_progress_path()).ok();
            let mut summary = String::new();

            for lec in &selected {
                let playlist = match client
                    .fetch_lecture_playlist(lec, parsed_quality, false)
                    .await
                {
                    Ok(p) => p,
                    Err(e) => return format_err("play", false, 1, &e.to_string()),
                };
                let mut stream = match PlaybackStream::start(
                    &client,
                    playlist,
                    StreamOptions {
                        views: parsed_views,
                        quality: parsed_quality,
                        audio_mode: AudioStreamMode::Passthrough,
                        ..Default::default()
                    },
                )
                .await
                {
                    Ok(s) => s,
                    Err(e) => return format_err("play", false, 1, &e.to_string()),
                };

                let play_res = if mode == "ipc" && cfg!(unix) {
                    play_supervised_ipc(
                        &mut stream,
                        lec,
                        parsed_views,
                        parsed_quality,
                        progress_store.as_mut(),
                        &db_path,
                    )
                    .await
                } else {
                    play_legacy_mpv(&mut stream).await
                };
                stream.shutdown().await;

                if let Err(e) = play_res {
                    return format_err("play", false, 1, &e);
                }
                summary.push_str(&format!("played Lec {:03}: {}\n", lec.seq_no, lec.topic));
            }

            CliOutcome::ok_stdout(summary)
        }

        Commands::Doctor {
            config_path,
            token_path,
            state_dir,
            library_path,
            legacy_mpv_mode,
        } => {
            let (config_path, token_path) = match doctor_paths(config_path, token_path) {
                Ok(paths) => paths,
                Err(e) => return format_err("doctor", json_mode, 1, &e),
            };
            let st_dir = state_dir.unwrap_or_else(default_state_dir);
            let opts = DoctorOptions {
                config_path,
                token_path,
                library_path: library_path.unwrap_or_else(|| st_dir.join("library.db")),
                state_dir: st_dir,
                runtime_base: None,
                legacy_mpv_mode,
            };
            let report = run_doctor(&opts);
            if json_mode {
                if report.ok {
                    let env = JsonEnvelope::success("doctor", report);
                    CliOutcome::ok_stdout(emit_json(&env))
                } else {
                    let env = JsonEnvelope::error_with_data(
                        "doctor",
                        report,
                        "one or more doctor checks failed",
                    );
                    CliOutcome::err_stderr(1, emit_json(&env))
                }
            } else {
                let mut out = String::new();
                for c in &report.checks {
                    out.push_str(&format!("[{:?}] {}: {}\n", c.status, c.name, c.detail));
                }
                if report.ok {
                    CliOutcome::ok_stdout(out)
                } else {
                    CliOutcome::err_stderr(1, out)
                }
            }
        }

        Commands::Library { action } => match action {
            LibraryAction::List { library_path } => {
                let db = library_path.unwrap_or_else(default_library_path);
                let result = Library::open(&db).and_then(|lib| {
                    if json_mode {
                        let records = lib.list_artifacts()?;
                        Ok(emit_json(&JsonEnvelope::success("library.list", records)))
                    } else {
                        let mut out = String::new();
                        for id in lib.list_artifact_ids()? {
                            out.push_str(&id);
                            out.push('\n');
                        }
                        Ok(out)
                    }
                });
                match result {
                    Ok(out) => CliOutcome::ok_stdout(out),
                    Err(e) => format_err("library.list", json_mode, 1, &e.to_string()),
                }
            }
            LibraryAction::Show {
                artifact_id,
                library_path,
            } => {
                let db = library_path.unwrap_or_else(default_library_path);
                match Library::open(&db).and_then(|lib| lib.get_artifact(&artifact_id)) {
                    Ok(Some(record)) => {
                        if json_mode {
                            let env = JsonEnvelope::success("library.show", record);
                            CliOutcome::ok_stdout(emit_json(&env))
                        } else {
                            CliOutcome::ok_stdout(format!(
                                "{} — {} ({} file(s))\n",
                                record.manifest.artifact_id,
                                record.manifest.lecture.topic,
                                record.files.len()
                            ))
                        }
                    }
                    Ok(None) => format_err(
                        "library.show",
                        json_mode,
                        1,
                        &format!("artifact not found: {artifact_id}"),
                    ),
                    Err(e) => format_err("library.show", json_mode, 1, &e.to_string()),
                }
            }
            LibraryAction::Verify {
                artifact_id,
                hash,
                container,
                latest,
                library_path,
            } => {
                let db = library_path.unwrap_or_else(default_library_path);
                let opts = VerifyOptions {
                    hash,
                    container,
                    latest_materialization: latest,
                };
                let res = Library::open(&db).and_then(|mut lib| match artifact_id {
                    Some(id) => Ok(vec![lib.verify(&id, opts)?]),
                    None => lib.verify_all(opts),
                });
                match res {
                    Ok(results) => {
                        let all_ok = results.iter().all(|v| v.ok);
                        if json_mode {
                            if all_ok {
                                let env = JsonEnvelope::success("library.verify", results);
                                CliOutcome::ok_stdout(emit_json(&env))
                            } else {
                                let env = JsonEnvelope::error_with_data(
                                    "library.verify",
                                    results,
                                    "one or more artifacts failed verification",
                                );
                                CliOutcome::err_stderr(1, emit_json(&env))
                            }
                        } else {
                            let mut out = String::new();
                            for v in &results {
                                out.push_str(&format!(
                                    "{}: {}\n",
                                    v.artifact_id,
                                    if v.ok { "OK" } else { "FAILED" }
                                ));
                            }
                            if all_ok {
                                CliOutcome::ok_stdout(out)
                            } else {
                                CliOutcome::err_stderr(1, out)
                            }
                        }
                    }
                    Err(e) => format_err("library.verify", json_mode, 1, &e.to_string()),
                }
            }
        },

        Commands::Serve { port, library_path } => {
            if port == 0 {
                return format_err("serve", json_mode, 1, "port must be between 1 and 65535");
            }
            let base_url = format!("http://localhost:{port}/api/v1");
            if json_mode {
                if let Err(e) = doctor_paths(None, None) {
                    return format_err("serve", true, 1, &e);
                }
                let payload = json!({
                    "status": "ready",
                    "port": port,
                    "baseURL": base_url,
                    "health": format!("{base_url}/health"),
                    "note": "serve --json validates configuration without blocking; omit --json to start the loopback server",
                });
                let env = JsonEnvelope::success("serve", payload);
                return CliOutcome::ok_stdout(emit_json(&env));
            }

            #[cfg(feature = "server")]
            {
                let (config_path, token_path) = match doctor_paths(None, None) {
                    Ok(paths) => paths,
                    Err(e) => return format_err("serve", false, 1, &e),
                };
                let st_dir = default_state_dir();
                let db = library_path.unwrap_or_else(|| st_dir.join("library.db"));
                let state = std::sync::Arc::new(crate::server::ServerState {
                    library_path: db.clone(),
                    doctor_opts: DoctorOptions {
                        config_path,
                        token_path,
                        state_dir: st_dir,
                        library_path: db,
                        runtime_base: None,
                        legacy_mpv_mode: false,
                    },
                });
                match crate::server::serve_loopback(port, state).await {
                    Ok(()) => CliOutcome::ok_stdout(String::new()),
                    Err(e) => format_err("serve", false, 1, &e.to_string()),
                }
            }

            #[cfg(not(feature = "server"))]
            {
                let _ = library_path;
                format_err(
                    "serve",
                    false,
                    1,
                    "HTTP server support is disabled in this build; rebuild with `--features server`",
                )
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PlaybackEnd {
    /// mpv redirects playlist-like entries and continues playback.
    Continue,
    /// Playback ended cleanly.
    End,
    /// Playback ended with a terminal error.
    Fail(&'static str),
}

/// Classifies an mpv `end-file` event: only
/// eof/stop/quit are clean, redirect continues, and every other reason
/// (including `error` and unknown peer-controlled reasons) is a failure.
fn classify_playback_end(reason: Option<&str>, auth_error: Option<bool>) -> PlaybackEnd {
    match reason {
        Some("eof") | Some("stop") | Some("quit") => PlaybackEnd::End,
        Some("redirect") => PlaybackEnd::Continue,
        Some("error") if auth_error == Some(true) => {
            PlaybackEnd::Fail("mpv playback failed: upstream authorization failed")
        }
        Some("error") => PlaybackEnd::Fail("mpv playback failed"),
        _ => PlaybackEnd::Fail("mpv playback ended unexpectedly"),
    }
}

#[derive(Debug, PartialEq)]
enum PlaybackStep {
    Continue,
    Seek(f64),
    Done { eof: bool },
    Failed(&'static str),
}

/// Folds supervised mpv events into playback progress. Playback succeeds
/// only after a clean `end-file` or `eof-reached`; the IPC stream closing or
/// a `shutdown` event before that is a failure.
struct PlaybackTracker {
    resume_at: Option<f64>,
    applied_resume: bool,
    last_pos: f64,
    duration: f64,
}

impl PlaybackTracker {
    fn new(resume_at: Option<f64>, duration: f64) -> Self {
        Self {
            resume_at,
            applied_resume: false,
            last_pos: 0.0,
            duration,
        }
    }

    fn on_event(&mut self, event: Option<&PlayerEvent>) -> PlaybackStep {
        let Some(event) = event else {
            return PlaybackStep::Failed("mpv IPC closed before playback finished");
        };
        let number = || event.data.as_ref().and_then(Value::as_f64);
        match (event.event.as_str(), event.name.as_deref()) {
            ("property-change", Some("time-pos")) => {
                let Some(pos) = number() else {
                    return PlaybackStep::Continue;
                };
                self.last_pos = pos;
                if self.applied_resume {
                    return PlaybackStep::Continue;
                }
                self.applied_resume = true;
                match self.resume_at {
                    Some(target) if self.duration <= 0.0 || target < self.duration * 0.95 => {
                        PlaybackStep::Seek(target)
                    }
                    _ => PlaybackStep::Continue,
                }
            }
            ("property-change", Some("duration")) => {
                if let Some(d) = number().filter(|d| *d > 0.0) {
                    self.duration = d;
                }
                PlaybackStep::Continue
            }
            ("property-change", Some("eof-reached"))
                if event.data.as_ref().and_then(Value::as_bool) == Some(true) =>
            {
                PlaybackStep::Done { eof: true }
            }
            ("end-file", _) => {
                match classify_playback_end(event.reason.as_deref(), event.auth_error) {
                    PlaybackEnd::Continue => PlaybackStep::Continue,
                    PlaybackEnd::End => PlaybackStep::Done {
                        eof: event.reason.as_deref() == Some("eof"),
                    },
                    PlaybackEnd::Fail(msg) => PlaybackStep::Failed(msg),
                }
            }
            ("shutdown", _) => PlaybackStep::Failed("mpv shut down before playback finished"),
            _ => PlaybackStep::Continue,
        }
    }
}

/// Turns the status `PlayerSession::close` reports into the playback result.
fn mpv_exit_result(status: impartus_core::Result<ExitStatus>) -> Result<(), String> {
    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(format!("mpv exited with {s}")),
        Err(e) => Err(format!("mpv did not exit cleanly: {e}")),
    }
}

#[cfg(unix)]
async fn play_supervised_ipc(
    stream: &mut PlaybackStream,
    lecture: &Lecture,
    view: View,
    quality: Quality,
    progress_store: Option<&mut StreamProgressStore>,
    library_path: &std::path::Path,
) -> Result<(), String> {
    let session = PlayerSession::start(PlayerOptions::default())
        .await
        .map_err(|e| e.to_string())?;
    if let Err(e) = session.load(&stream.master_url).await {
        let _ = session.close().await;
        return Err(e.to_string());
    }

    let resume_at = progress_store
        .as_deref()
        .and_then(|st| st.get(lecture.ttid))
        .filter(|e| !e.completed && e.position_seconds > 5.0)
        .map(|e| e.position_seconds);
    let mut tracker = PlaybackTracker::new(resume_at, stream.duration_seconds);
    let mut reached_eof = false;
    let mut stream_err: Option<String> = None;

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                break;
            }
            failure = stream.recv_failure() => {
                if let Some(f) = failure {
                    stream_err = Some(f.to_string());
                    break;
                }
            }
            ev = session.client().next_event() => {
                match tracker.on_event(ev.as_ref()) {
                    PlaybackStep::Continue => {}
                    PlaybackStep::Seek(target) => {
                        let _ = session.seek_absolute(target).await;
                    }
                    PlaybackStep::Done { eof } => {
                        reached_eof = eof;
                        break;
                    }
                    PlaybackStep::Failed(msg) => {
                        stream_err = Some(msg.to_string());
                        break;
                    }
                }
            }
        }
    }

    let exit = mpv_exit_result(session.close().await);

    let (last_pos, duration) = (tracker.last_pos, tracker.duration);
    if let Some(store) = progress_store.filter(|_| last_pos > 0.0 || reached_eof) {
        let _ = store
            .upsert(lecture.ttid, last_pos, duration, reached_eof, view, quality)
            .and_then(|entry| {
                StreamProgressStore::sync_to_library(&mut Library::open(library_path)?, &entry)
            });
    }

    match stream_err {
        Some(err) => Err(err),
        None => exit,
    }
}

#[cfg(not(unix))]
async fn play_supervised_ipc(
    stream: &mut PlaybackStream,
    _lecture: &Lecture,
    _view: View,
    _quality: Quality,
    _progress_store: Option<&mut StreamProgressStore>,
    _library_path: &std::path::Path,
) -> Result<(), String> {
    play_legacy_mpv(stream).await
}

async fn play_legacy_mpv(stream: &mut PlaybackStream) -> Result<(), String> {
    let mut child = impartus_core::process::command("mpv")
        .args(["--no-config", "--load-scripts=no", "--", &stream.master_url])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("start mpv: {e}"))?;

    tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            Ok(())
        }
        failure = stream.recv_failure() => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            match failure {
                Some(f) => Err(format!("legacy playback failed: {f}")),
                None => Ok(()),
            }
        }
        status = child.wait() => {
            if let Some(f) = stream.try_recv_failure() {
                return Err(format!("legacy playback failed: {f}"));
            }
            match status {
                Ok(s) if s.success() => Ok(()),
                Ok(s) => Err(format!("mpv exited with status {s}")),
                Err(e) => Err(format!("mpv execution failed: {e}")),
            }
        }
    }
}

fn format_err(command: &str, json_mode: bool, exit_code: i32, msg: &str) -> CliOutcome {
    if json_mode {
        let env: JsonEnvelope<Value> = JsonEnvelope::error(command, msg);
        CliOutcome::err_stderr(exit_code, emit_json(&env))
    } else {
        CliOutcome::err_stderr(exit_code, format!("error: {}\n", scrub_text(msg)))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        PlaybackEnd, PlaybackStep, PlaybackTracker, classify_playback_end, mpv_exit_result,
    };
    use impartus_core::player::{IpcClient, PlayerEvent};
    use serde_json::{Value, json};
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn audio_override_does_not_consume_global_flags() {
        use clap::Parser;
        for (flag, expected) in [
            (None, None),
            (Some("--audio-only"), Some(true)),
            (Some("--audio-only=true"), Some(true)),
            (Some("--audio-only=false"), Some(false)),
        ] {
            let args = ["download", "-s", "1", "-S", "2"]
                .into_iter()
                .chain(flag)
                .chain(["--json"])
                .map(String::from)
                .collect::<Vec<_>>();
            let (args, json) = super::json_envelope::strip_global_json_flag(&args);
            assert!(json);
            let super::Commands::Download { audio_only, .. } =
                super::Cli::try_parse_from(std::iter::once("impartus".into()).chain(args))
                    .unwrap()
                    .command
            else {
                panic!()
            };
            assert_eq!(audio_only, expected);
        }
    }

    fn event(
        event: &str,
        name: Option<&str>,
        data: Option<Value>,
        reason: Option<&str>,
    ) -> PlayerEvent {
        PlayerEvent {
            event: event.into(),
            name: name.map(Into::into),
            data,
            reason: reason.map(Into::into),
            auth_error: None,
        }
    }

    #[test]
    fn playback_only_succeeds_after_a_clean_end() {
        let mut t = PlaybackTracker::new(None, 0.0);
        assert_eq!(
            t.on_event(None),
            PlaybackStep::Failed("mpv IPC closed before playback finished")
        );
        assert_eq!(
            t.on_event(Some(&event("shutdown", None, None, None))),
            PlaybackStep::Failed("mpv shut down before playback finished")
        );
        assert_eq!(
            t.on_event(Some(&event("end-file", None, None, Some("eof")))),
            PlaybackStep::Done { eof: true }
        );
        assert_eq!(
            t.on_event(Some(&event("end-file", None, None, Some("quit")))),
            PlaybackStep::Done { eof: false }
        );
        assert_eq!(
            t.on_event(Some(&event("end-file", None, None, Some("redirect")))),
            PlaybackStep::Continue
        );
        assert_eq!(
            t.on_event(Some(&event(
                "property-change",
                Some("eof-reached"),
                Some(json!(true)),
                None
            ))),
            PlaybackStep::Done { eof: true }
        );
    }

    #[test]
    fn tracker_seeks_to_the_resume_point_once_and_records_progress() {
        let mut t = PlaybackTracker::new(Some(120.0), 0.0);
        let duration = event(
            "property-change",
            Some("duration"),
            Some(json!(600.0)),
            None,
        );
        assert_eq!(t.on_event(Some(&duration)), PlaybackStep::Continue);
        let pos = |v: f64| event("property-change", Some("time-pos"), Some(json!(v)), None);
        assert_eq!(t.on_event(Some(&pos(0.5))), PlaybackStep::Seek(120.0));
        assert_eq!(t.on_event(Some(&pos(121.0))), PlaybackStep::Continue);
        assert_eq!((t.last_pos, t.duration), (121.0, 600.0));

        let mut near_end = PlaybackTracker::new(Some(590.0), 600.0);
        assert_eq!(near_end.on_event(Some(&pos(1.0))), PlaybackStep::Continue);
    }

    async fn drive(frames: &[Value]) -> PlaybackStep {
        let (ours, mut peer) = tokio::io::duplex(64 * 1024);
        let (r, w) = tokio::io::split(ours);
        let client = IpcClient::from_io(r, w, Duration::from_secs(1));
        for frame in frames {
            peer.write_all(format!("{frame}\n").as_bytes())
                .await
                .unwrap();
        }
        drop(peer);
        let mut tracker = PlaybackTracker::new(None, 0.0);
        loop {
            match tracker.on_event(client.next_event().await.as_ref()) {
                PlaybackStep::Continue | PlaybackStep::Seek(_) => {}
                end => return end,
            }
        }
    }

    #[tokio::test]
    async fn mpv_crash_or_shutdown_without_end_file_fails_playback() {
        let progress = json!({ "event": "property-change", "name": "time-pos", "data": 12.5 });
        assert_eq!(
            drive(std::slice::from_ref(&progress)).await,
            PlaybackStep::Failed("mpv IPC closed before playback finished")
        );
        assert_eq!(
            drive(&[progress.clone(), json!({ "event": "shutdown" })]).await,
            PlaybackStep::Failed("mpv shut down before playback finished")
        );
        assert_eq!(
            drive(&[
                progress,
                json!({ "event": "end-file", "reason": "eof" }),
                json!({ "event": "shutdown" }),
            ])
            .await,
            PlaybackStep::Done { eof: true }
        );
    }

    #[cfg(unix)]
    #[test]
    fn mpv_exit_status_decides_an_otherwise_clean_playback() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::ExitStatus;

        assert_eq!(mpv_exit_result(Ok(ExitStatus::from_raw(0))), Ok(()));
        let code = mpv_exit_result(Ok(ExitStatus::from_raw(2 << 8))).unwrap_err();
        assert!(code.contains("exit status: 2"), "{code}");
        let signal = mpv_exit_result(Ok(ExitStatus::from_raw(11))).unwrap_err();
        assert!(signal.contains("signal: 11"), "{signal}");
        let lost = mpv_exit_result(Err(impartus_core::Error::PlayerDisconnected(
            "mpv did not exit after SIGKILL".into(),
        )))
        .unwrap_err();
        assert!(lost.contains("did not exit after SIGKILL"), "{lost}");
    }

    #[test]
    fn end_file_error_is_not_a_clean_playback_end() {
        assert_eq!(
            classify_playback_end(Some("error"), None),
            PlaybackEnd::Fail("mpv playback failed")
        );
        assert_eq!(
            classify_playback_end(Some("error"), Some(true)),
            PlaybackEnd::Fail("mpv playback failed: upstream authorization failed")
        );
        assert_eq!(
            classify_playback_end(Some("peer-controlled"), None),
            PlaybackEnd::Fail("mpv playback ended unexpectedly")
        );
        assert_eq!(
            classify_playback_end(None, None),
            PlaybackEnd::Fail("mpv playback ended unexpectedly")
        );
        assert_eq!(classify_playback_end(Some("eof"), None), PlaybackEnd::End);
        assert_eq!(classify_playback_end(Some("stop"), None), PlaybackEnd::End);
        assert_eq!(classify_playback_end(Some("quit"), None), PlaybackEnd::End);
        assert_eq!(
            classify_playback_end(Some("redirect"), None),
            PlaybackEnd::Continue
        );
    }
}
