//! Environment, permission, runtime, and SQLite library health checks matching
//! `internal/cli/cli_doctor.go` without any CLI or stdout coupling.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

use crate::config::Config;
use crate::error::Error;
use crate::library::Library;
use crate::player;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub name: String,
    pub status: CheckStatus,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub ok: bool,
    pub checks: Vec<DoctorCheck>,
}

#[derive(Debug, Clone)]
pub struct DoctorOptions {
    pub config_path: PathBuf,
    pub token_path: PathBuf,
    pub state_dir: PathBuf,
    pub library_path: PathBuf,
    pub runtime_base: Option<PathBuf>,
    pub legacy_mpv_mode: bool,
}

/// Runs the 7 ordered health checks (`mpv`, `ffmpeg`, `config`, `token`, `state`, `runtime`, `library`).
pub fn run_doctor(opts: &DoctorOptions) -> DoctorReport {
    let mut checks = vec![
        check_binary("mpv"),
        check_binary("ffmpeg"),
        check_config(&opts.config_path),
        check_token(&opts.token_path),
    ];
    let state = check_state_dir(&opts.state_dir);
    let state_ready = state.status == CheckStatus::Pass;
    checks.push(state);
    checks.push(check_runtime_dir(
        opts.runtime_base.as_deref(),
        opts.legacy_mpv_mode,
    ));
    // Even preparing a nested DB directory would write beneath a rejected state path.
    checks.push(if state_ready {
        check_library(&opts.library_path)
    } else {
        DoctorCheck {
            name: "library".into(),
            status: CheckStatus::Fail,
            detail: "library check skipped: state directory check failed".into(),
        }
    });
    let ok = checks.iter().all(|c| c.status != CheckStatus::Fail);
    DoctorReport { ok, checks }
}

fn find_on_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        let Ok(meta) = fs::metadata(&candidate) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o111 == 0 {
                continue;
            }
        }
        return Some(candidate);
    }
    None
}

fn check_binary(name: &str) -> DoctorCheck {
    match find_on_path(name) {
        Some(path) => DoctorCheck {
            name: name.to_string(),
            status: CheckStatus::Pass,
            detail: path.display().to_string(),
        },
        None => DoctorCheck {
            name: name.to_string(),
            status: CheckStatus::Fail,
            detail: format!("{name} is not available on PATH"),
        },
    }
}

fn check_config(path: &Path) -> DoctorCheck {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return DoctorCheck {
                name: "config".into(),
                status: CheckStatus::Warn,
                detail: format!("config file not found at {}", path.display()),
            };
        }
        Err(e) => {
            return DoctorCheck {
                name: "config".into(),
                status: CheckStatus::Fail,
                detail: format!("cannot stat config file: {e}"),
            };
        }
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return DoctorCheck {
            name: "config".into(),
            status: CheckStatus::Fail,
            detail: format!(
                "config path is a symlink or non-regular file: {}",
                path.display()
            ),
        };
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return DoctorCheck {
                name: "config".into(),
                status: CheckStatus::Fail,
                detail: format!(
                    "config file {} has group/world permissions; tighten to 0600",
                    path.display()
                ),
            };
        }
    }
    match Config::load(Some(path)) {
        Ok(_) => DoctorCheck {
            name: "config".into(),
            status: CheckStatus::Pass,
            detail: path.display().to_string(),
        },
        Err(e) => DoctorCheck {
            name: "config".into(),
            status: CheckStatus::Fail,
            // Both serde and runtime validators can quote the supplied value.
            detail: match e {
                Error::Json(err) => format!(
                    "invalid config JSON or field type at line {}, column {}",
                    err.line(),
                    err.column()
                ),
                Error::Io(err) => format!("cannot read config file: {}", err.kind()),
                Error::CredentialsRequired => "username and password are required".into(),
                Error::InvalidSelection(_) => "invalid selection in config".into(),
                _ => "config or environment overrides failed validation".into(),
            },
        },
    }
}

fn check_token(path: &Path) -> DoctorCheck {
    if path.as_os_str().is_empty() {
        return DoctorCheck {
            name: "token".into(),
            status: CheckStatus::Fail,
            detail: "token path is empty".into(),
        };
    }
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return DoctorCheck {
                name: "token".into(),
                status: CheckStatus::Warn,
                detail: format!("token file not found at {}", path.display()),
            };
        }
        Err(e) => {
            return DoctorCheck {
                name: "token".into(),
                status: CheckStatus::Fail,
                detail: format!("cannot stat token file: {e}"),
            };
        }
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return DoctorCheck {
            name: "token".into(),
            status: CheckStatus::Fail,
            detail: format!(
                "token path is a symlink or non-regular file: {}",
                path.display()
            ),
        };
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return DoctorCheck {
                name: "token".into(),
                status: CheckStatus::Fail,
                detail: format!(
                    "token file {} has group/world permissions; tighten to 0600",
                    path.display()
                ),
            };
        }
    }
    DoctorCheck {
        name: "token".into(),
        status: CheckStatus::Pass,
        detail: path.display().to_string(),
    }
}

fn check_state_dir(dir: &Path) -> DoctorCheck {
    if let Err(err) = crate::library::prepare_private_state_dir(dir) {
        return DoctorCheck {
            name: "state".into(),
            status: CheckStatus::Fail,
            detail: format!("{}: {err}", dir.display()),
        };
    }

    let probe = dir.join(format!(".doctor-probe-{}", Uuid::new_v4().simple()));
    match fs::write(&probe, b"ok") {
        Ok(()) => {
            let _ = fs::remove_file(&probe);
            DoctorCheck {
                name: "state".into(),
                status: CheckStatus::Pass,
                detail: dir.display().to_string(),
            }
        }
        Err(e) => DoctorCheck {
            name: "state".into(),
            status: CheckStatus::Fail,
            detail: format!("state dir is not writable: {e}"),
        },
    }
}

fn check_runtime_dir(runtime_base: Option<&Path>, legacy_mpv_mode: bool) -> DoctorCheck {
    if legacy_mpv_mode {
        return DoctorCheck {
            name: "runtime".into(),
            status: CheckStatus::Warn,
            detail: "legacy mpv mode enabled; supervised IPC runtime check skipped".into(),
        };
    }
    match player::check_runtime(runtime_base) {
        Ok(()) => DoctorCheck {
            name: "runtime".into(),
            status: CheckStatus::Pass,
            detail: "private Unix IPC runtime ready".into(),
        },
        Err(e) => DoctorCheck {
            name: "runtime".into(),
            status: CheckStatus::Fail,
            detail: e.to_string(),
        },
    }
}

fn check_library(path: &Path) -> DoctorCheck {
    match Library::open(path).and_then(|lib| lib.check()) {
        Ok(()) => DoctorCheck {
            name: "library".into(),
            status: CheckStatus::Pass,
            detail: format!("WAL library healthy at {}", path.display()),
        },
        Err(e) => DoctorCheck {
            name: "library".into(),
            status: CheckStatus::Fail,
            detail: e.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn doctor_rejects_invalid_types_and_values_without_echoing_input() {
        let dir = tempdir().unwrap();
        let cfg = dir.path().join("config.json");
        for input in [
            r#"{"numWorkers":"SYNTHETIC_MARKER"}"#,
            r#"{"username":"demo","password":"test","baseUrl":"https://example.invalid","quality":"SYNTHETIC_MARKER"}"#,
        ] {
            fs::write(&cfg, input).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&cfg, fs::Permissions::from_mode(0o600)).unwrap();
            }
            let check = check_config(&cfg);
            assert_eq!(check.status, CheckStatus::Fail);
            assert!(!check.detail.contains("SYNTHETIC_MARKER"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn doctor_does_not_create_a_database_beneath_rejected_state() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let state = dir.path().join("state");
        fs::create_dir(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o750)).unwrap();
        let report = run_doctor(&DoctorOptions {
            config_path: dir.path().join("config.json"),
            token_path: dir.path().join("token"),
            state_dir: state.clone(),
            library_path: state.join("nested/library.db"),
            runtime_base: None,
            legacy_mpv_mode: true,
        });
        assert_eq!(report.checks[4].status, CheckStatus::Fail);
        assert_eq!(report.checks[6].status, CheckStatus::Fail);
        assert_eq!(fs::read_dir(&state).unwrap().count(), 0);
        assert_eq!(
            fs::metadata(&state).unwrap().permissions().mode() & 0o777,
            0o750
        );
    }

    #[cfg(unix)]
    #[test]
    fn doctor_checks_actual_database_parent_before_creation_or_migration() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = tempdir().unwrap();
        let parent = dir.path().join("other");
        fs::create_dir(&parent).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o750)).unwrap();
        let db = parent.join("library.db");
        assert_eq!(check_library(&db).status, CheckStatus::Fail);
        assert!(!db.exists());

        // Opening an existing empty database would initialize the schema.
        fs::write(&db, b"").unwrap();
        fs::set_permissions(&db, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(check_library(&db).status, CheckStatus::Fail);
        assert_eq!(fs::metadata(&db).unwrap().len(), 0);

        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
        let link = dir.path().join("link");
        symlink(&parent, &link).unwrap();
        assert_eq!(
            check_library(&link.join("new.db")).status,
            CheckStatus::Fail
        );
        assert!(!parent.join("new.db").exists());
    }

    #[test]
    fn doctor_checks_config_token_state_runtime_and_library() {
        let dir = tempdir().unwrap();
        let cfg = dir.path().join("config.json");
        let tok = dir.path().join("token");
        let state = dir.path().join("state");
        let lib_db = state.join("library.db");
        let rt = dir.path().join("rt");

        // Missing config & token -> Warn; valid state/runtime/library -> Pass
        let r1 = run_doctor(&DoctorOptions {
            config_path: cfg.clone(),
            token_path: tok.clone(),
            state_dir: state.clone(),
            library_path: lib_db.clone(),
            runtime_base: Some(rt.clone()),
            legacy_mpv_mode: false,
        });
        assert_eq!(r1.checks.len(), 7);
        assert_eq!(r1.checks[2].status, CheckStatus::Warn);
        assert_eq!(r1.checks[3].status, CheckStatus::Warn);
        assert_eq!(r1.checks[4].status, CheckStatus::Pass);
        assert_eq!(r1.checks[5].status, CheckStatus::Pass);
        assert_eq!(r1.checks[6].status, CheckStatus::Pass);

        // World-readable config fails
        fs::write(
            &cfg,
            br#"{"username":"demo","password":"test","baseUrl":"https://example.invalid"}"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&cfg, fs::Permissions::from_mode(0o644)).unwrap();
        }
        let r2 = run_doctor(&DoctorOptions {
            config_path: cfg.clone(),
            token_path: tok.clone(),
            state_dir: state.clone(),
            library_path: lib_db.clone(),
            runtime_base: Some(rt.clone()),
            legacy_mpv_mode: true,
        });
        assert_eq!(r2.checks[2].status, CheckStatus::Fail);
        assert_eq!(r2.checks[5].status, CheckStatus::Warn);
        assert!(!r2.ok);

        // Tightening config to 0600 passes
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&cfg, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let r3 = run_doctor(&DoctorOptions {
            config_path: cfg,
            token_path: tok,
            state_dir: state,
            library_path: lib_db,
            runtime_base: Some(rt),
            legacy_mpv_mode: false,
        });
        assert_eq!(r3.checks[2].status, CheckStatus::Pass);
    }
}
