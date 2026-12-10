use std::path::PathBuf;
use thiserror::Error;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Error)]
pub enum Error {
    #[error("username and password are required")]
    CredentialsRequired,

    #[error("invalid configuration: {0}")]
    InvalidConfig(String),

    #[error("authentication failed during {operation} (status {status})")]
    Authentication { operation: String, status: u16 },

    #[error(
        "media origin {origin} is not in mediaOrigins (IMPARTUS_MEDIA_ORIGINS); strictMediaOrigins refused the request before it was sent"
    )]
    StrictMediaOriginRefused { origin: String },

    #[error(
        "media origin {origin} is not in mediaOrigins (IMPARTUS_MEDIA_ORIGINS) and returned status {status} without credentials"
    )]
    UnconfiguredMediaOrigin { origin: String, status: u16 },

    #[error("no lectures available after filtering ({0})")]
    NoLecturesAfterFiltering(String),

    #[error("no playable streams found for lecture")]
    NoStreams,

    #[error("requested quality {requested:?} is unavailable; available qualities: {}", available.join(", "))]
    QualityUnavailable {
        requested: String,
        available: Vec<String>,
    },

    #[error("invalid selection: {0}")]
    InvalidSelection(String),

    #[error("container signature mismatch for {} (expected {container})", path.display())]
    ContainerMismatch { path: PathBuf, container: String },

    #[error("file changed while reading: {0}")]
    FileUnstable(String),

    #[error("job not found: {0}")]
    JobNotFound(String),

    #[error("job is already in a terminal state: {0}")]
    JobTerminal(String),

    #[error("invalid job state transition: {0}")]
    JobTransition(String),

    #[error("job output file changed during completion: {0}")]
    JobOutputUnstable(String),

    #[error("lock is already held: {}", .0.display())]
    LockHeld(PathBuf),

    #[error("terminal event has already been emitted")]
    TerminalEventAlreadyEmitted,

    #[error("player IPC disconnected: {0}")]
    PlayerDisconnected(String),

    #[error("player IPC pending request limit reached")]
    PlayerPendingLimit,

    #[error("player command failed: {0}")]
    PlayerCommandFailed(&'static str),

    #[error("playlist parse error: {0}")]
    PlaylistParse(String),

    #[error("crypto error: {0}")]
    Crypto(String),

    #[error("ffmpeg failed: {0}")]
    Ffmpeg(String),

    #[error("http error: {0}")]
    Http(String),

    #[error("sqlite error: {0}")]
    Database(#[from] rusqlite::Error),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("url parse error: {0}")]
    Url(#[from] url::ParseError),
}
