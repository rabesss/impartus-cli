//! Every child process the app starts goes through here so none of them
//! inherits the login credentials from the environment.

use std::ffi::OsStr;

pub const CREDENTIAL_ENV_VARS: [&str; 2] = ["IMPARTUS_USERNAME", "IMPARTUS_PASSWORD"];

pub fn command(program: impl AsRef<OsStr>) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(program);
    for name in CREDENTIAL_ENV_VARS {
        cmd.env_remove(name);
    }
    cmd
}

pub fn blocking_command(program: impl AsRef<OsStr>) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    for name in CREDENTIAL_ENV_VARS {
        cmd.env_remove(name);
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    fn removes_credentials(cmd: &std::process::Command) -> bool {
        CREDENTIAL_ENV_VARS.iter().all(|name| {
            cmd.get_envs()
                .any(|(key, value)| key == *name && value.is_none())
        })
    }

    #[test]
    fn both_builders_drop_the_login_environment() {
        assert!(removes_credentials(command("stub").as_std()));
        assert!(removes_credentials(&blocking_command("stub")));
    }
}
