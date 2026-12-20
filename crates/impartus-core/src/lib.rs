//! `impartus-core` owns the Impartus domain logic with no CLI or GUI runtime
//! dependencies. The `impartus` CLI and the Rune desktop GUI both build on it.

pub mod artifact;
pub mod client;
pub mod config;
pub mod crypto;
pub mod doctor;
pub mod downloader;
pub mod error;
pub mod events;
pub mod library;
pub mod lockfile;
pub mod models;
pub mod player;
pub mod process;
mod retry;
pub mod secrets;
pub mod selection;
pub mod stream;
pub mod watch;

pub use config::Config;
pub use error::{Error, Result};

/// Release builds set `IMPARTUS_BUILD_VERSION` to the release-please version.
pub const VERSION: &str = match option_env!("IMPARTUS_BUILD_VERSION") {
    Some(version) if !version.is_empty() => version,
    _ => include_str!("../../../version.txt").trim_ascii(),
};

#[cfg(test)]
mod test_support {
    pub(crate) fn private_tempdir() -> std::io::Result<tempfile::TempDir> {
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        builder.tempdir()
    }
}
