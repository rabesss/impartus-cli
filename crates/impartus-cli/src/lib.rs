//! Thin, TUI-free Rust CLI library boundary powered by `impartus-core`.

pub mod help;
pub mod json_envelope;
#[cfg(feature = "server")]
pub mod server;

use clap::{Parser, Subcommand};
use impartus_core::Config;
use impartus_core::client::ImpartusClient;
use impartus_core::config::{DEFAULT_CONFIG_PATH, DEFAULT_TOKEN_CACHE_PATH};
use impartus_core::doctor::{DoctorOptions, run_doctor};
use impartus_core::events::scrub_text;
use impartus_core::library::{Library, VerifyOptions};
use serde::Serialize;
use serde_json::{Value, json};
use std::path::PathBuf;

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
    Courses,
    Lectures {
        #[arg(short = 's', long = "subject")]
        subject: i64,
        #[arg(short = 'S', long = "session")]
        session: i64,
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

fn default_state_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("impartus");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".local/state/impartus");
    }
    PathBuf::from(".impartus-state")
}

fn doctor_options(
    config_path: Option<PathBuf>,
    token_path: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    library_path: Option<PathBuf>,
    legacy_mpv_mode: bool,
) -> DoctorOptions {
    let config_path = config_path.unwrap_or_else(|| DEFAULT_CONFIG_PATH.into());
    let token_path = token_path.unwrap_or_else(|| {
        if let Ok(path) = std::env::var("IMPARTUS_TOKEN_CACHE") {
            return if path.trim().is_empty() {
                DEFAULT_TOKEN_CACHE_PATH.into()
            } else {
                path.into()
            };
        }
        // A missing config uses defaults. An unreadable or rejected config cannot
        // tell us which cache to inspect, so don't report an unrelated cache as OK.
        match std::fs::symlink_metadata(&config_path) {
            Ok(meta) if meta.is_file() => Config::load(Some(&config_path))
                .map(|cfg| cfg.token_cache_path)
                .unwrap_or_default(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                DEFAULT_TOKEN_CACHE_PATH.into()
            }
            _ => PathBuf::new(),
        }
    });
    let state_dir = state_dir.unwrap_or_else(default_state_dir);
    DoctorOptions {
        config_path,
        token_path,
        library_path: library_path.unwrap_or_else(|| state_dir.join("library.db")),
        state_dir,
        runtime_base: None,
        legacy_mpv_mode,
    }
}

async fn authenticated_client() -> impartus_core::Result<ImpartusClient> {
    let cfg = Config::load(None)?;
    let client = ImpartusClient::from_config(&cfg)?;
    client.login(&cfg).await?;
    Ok(client)
}

fn emit_json<T: Serialize>(env: &JsonEnvelope<T>) -> String {
    let mut s = serde_json::to_string_pretty(env).unwrap_or_else(|_| "{}".into());
    s.push('\n');
    s
}

/// Executes the CLI with `args` (excluding argv[0]) and returns structured exit code + streams.
pub async fn run(raw_args: &[String]) -> CliOutcome {
    let (args, json_mode) = strip_global_json_flag(raw_args);

    // No-arg behavior: `--json` emits root capability envelope; bare invocation prints help to stderr and exits 2.
    if args.is_empty() {
        if json_mode {
            let env = JsonEnvelope::success("help", root_capability());
            return CliOutcome::ok_stdout(emit_json(&env));
        }
        return CliOutcome::err_stderr(2, render_root_human());
    }

    // Explicit rejection of removed TUI mode (desktop GUI lives in separate anomalyco/rune crate).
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
                version: env!("CARGO_PKG_VERSION"),
                build_date: option_env!("IMPARTUS_BUILD_DATE").unwrap_or("unknown"),
            };
            if json_mode {
                let env = JsonEnvelope::success("version", payload);
                CliOutcome::ok_stdout(emit_json(&env))
            } else {
                CliOutcome::ok_stdout(format!(
                    "{} {} ({})\n",
                    payload.name, payload.version, payload.build_date
                ))
            }
        }

        Commands::Courses => {
            let client = match authenticated_client().await {
                Ok(c) => c,
                Err(e) => return format_err("courses", json_mode, 1, &e.to_string()),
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

        Commands::Lectures { subject, session } => {
            let client = match authenticated_client().await {
                Ok(c) => c,
                Err(e) => return format_err("lectures", json_mode, 1, &e.to_string()),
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

        Commands::Doctor {
            config_path,
            token_path,
            state_dir,
            library_path,
            legacy_mpv_mode,
        } => {
            let opts = doctor_options(
                config_path,
                token_path,
                state_dir,
                library_path,
                legacy_mpv_mode,
            );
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
                let db = library_path.unwrap_or_else(|| default_state_dir().join("library.db"));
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
                let db = library_path.unwrap_or_else(|| default_state_dir().join("library.db"));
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
                let db = library_path.unwrap_or_else(|| default_state_dir().join("library.db"));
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
                let doctor_opts = doctor_options(None, None, None, library_path, false);
                let state = std::sync::Arc::new(crate::server::ServerState {
                    library_path: doctor_opts.library_path.clone(),
                    doctor_opts,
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
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn root_and_command_help_match_the_parser() {
        let cli = Cli::command();
        let cap = root_capability();
        let human = render_root_human();
        let names: Vec<_> = cap.commands.iter().map(|item| item.name).collect();
        let parsed: Vec<_> = cli.get_subcommands().map(|cmd| cmd.get_name()).collect();
        assert_eq!(names, parsed);
        for item in cap.commands {
            assert!(human.contains(item.usage));
            assert!(help::command_help(item.name).is_some());
            let command = cli.find_subcommand(item.name).unwrap();
            for sub in command.get_subcommands() {
                let topic = format!("{}.{}", item.name, sub.get_name());
                assert!(help::command_help(&topic).is_some());
            }
        }
    }
}
