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
