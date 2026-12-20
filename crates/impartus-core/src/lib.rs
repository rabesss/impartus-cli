//! `impartus-core` owns all Impartus domain logic without any TUI, CLI, or GUI
//! runtime dependencies. It exposes a clean library boundary for both a thin
//! headless CLI binary and a separate `anomalyco/rune` native desktop GUI.

pub mod artifact;
pub mod client;
pub mod config;
pub mod crypto;
pub mod downloader;
pub mod error;
pub mod library;
pub mod models;
mod private_files;
pub mod secrets;
pub mod selection;

pub use config::Config;
pub use error::{Error, Result};
