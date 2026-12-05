//! Environment, permission, runtime, and SQLite library health checks matching
//! `internal/cli/cli_doctor.go` without any CLI or stdout coupling.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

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
    let checks = vec![
        check_binary("mpv"),
        check_binary("ffmpeg"),
        check_config(&opts.config_path),
        check_token(&opts.token_path),
        check_state_dir(&opts.state_dir),
        check_runtime_dir(opts.runtime_base.as_deref(), opts.legacy_mpv_mode),
        check_library(&opts.library_path),
    ];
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
    match fs::read_to_string(path).and_then(|s| {
        serde_json::from_str::<serde_json::Value>(&s)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }) {
        Ok(_) => DoctorCheck {
            name: "config".into(),
            status: CheckStatus::Pass,
            detail: path.display().to_string(),
        },
        Err(e) => DoctorCheck {
            name: "config".into(),
            status: CheckStatus::Fail,
            detail: format!("invalid config JSON: {e}"),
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
    if !dir.exists() {
        if let Err(e) = fs::create_dir_all(dir) {
            return DoctorCheck {
                name: "state".into(),
                status: CheckStatus::Fail,
                detail: format!("cannot create state dir: {e}"),
            };
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
    }
    let meta = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) => {
            return DoctorCheck {
                name: "state".into(),
                status: CheckStatus::Fail,
                detail: format!("cannot stat state dir: {e}"),
            };
        }
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return DoctorCheck {
            name: "state".into(),
            status: CheckStatus::Fail,
            detail: format!("state dir is not a real directory: {}", dir.display()),
        };
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if meta.permissions().mode() & 0o777 != 0o700 {
            return DoctorCheck {
                name: "state".into(),
                status: CheckStatus::Fail,
                detail: format!("state dir {} must have 0700 permissions", dir.display()),
            };
        }
        // SAFETY: `geteuid` has no preconditions.
        if meta.uid() != unsafe { libc::geteuid() } {
            return DoctorCheck {
                name: "state".into(),
                status: CheckStatus::Fail,
                detail: format!("state dir {} is not owned by current user", dir.display()),
            };
        }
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
        fs::write(&cfg, b"{}").unwrap();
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
