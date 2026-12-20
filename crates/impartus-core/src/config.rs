use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::env;
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;
use url::{Host, Url};

use crate::error::{Error, Result};
use crate::secrets::{ExposeSecret, SecretString};
use crate::selection::{AudioFormat, Quality, View};

pub const DEFAULT_CONFIG_PATH: &str = "./config.json";
pub const DEFAULT_TOKEN_CACHE_PATH: &str = ".token";

/// Returns the XDG config directory (`$XDG_CONFIG_HOME/impartus` or `~/.config/impartus`).
pub fn default_config_dir() -> PathBuf {
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg.trim()).join("impartus");
    }
    if let Ok(home) = env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home.trim()).join(".config").join("impartus");
    }
    PathBuf::from(".impartus-config")
}

/// Returns the XDG state directory (`$XDG_STATE_HOME/impartus` or `~/.local/state/impartus`).
pub fn default_state_dir() -> PathBuf {
    if let Ok(xdg) = env::var("XDG_STATE_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg.trim()).join("impartus");
    }
    if let Ok(home) = env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home.trim())
            .join(".local")
            .join("state")
            .join("impartus");
    }
    PathBuf::from(".impartus-state")
}

/// Default SQLite library path.
pub fn default_library_path() -> PathBuf {
    default_state_dir().join("library.db")
}

/// Default stream-only playback progress checkpoint path (preserves `library.db` schema v1).
pub fn default_stream_progress_path() -> PathBuf {
    default_state_dir().join("stream-progress.json")
}

/// Resolves the preferred config path: explicit path, `./config.json` if present, else XDG config.
pub fn resolve_default_config_path() -> PathBuf {
    let cwd_cfg = PathBuf::from(DEFAULT_CONFIG_PATH);
    if cwd_cfg.is_file() {
        return cwd_cfg;
    }
    let xdg_cfg = default_config_dir().join("config.json");
    if xdg_cfg.is_file() {
        return xdg_cfg;
    }
    cwd_cfg
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProgressConfig {
    pub enabled: bool,
    pub show_speed: bool,
    #[serde(rename = "showETA", alias = "showEta")]
    pub show_eta: bool,
    pub update_interval: String,
    pub speed_window_size: usize,
}

impl Default for ProgressConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            show_speed: false,
            show_eta: false,
            update_interval: "2s".to_string(),
            speed_window_size: 10,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WatchTarget {
    pub subject_id: i64,
    pub session_id: i64,
    #[serde(default)]
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WatchConfig {
    pub enabled: bool,
    pub poll_interval: String,
    pub max_lectures_per_cycle: usize,
    pub max_retries: usize,
    pub quality: String,
    pub views: String,
    pub audio_format: String,
    pub targets: Vec<WatchTarget>,
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            poll_interval: "5m".to_string(),
            max_lectures_per_cycle: 3,
            max_retries: 3,
            quality: "144".to_string(),
            views: "left".to_string(),
            audio_format: "mp3".to_string(),
            targets: Vec::new(),
        }
    }
}

/// Safe, non-secret snapshot of `Config` suitable for a Rune GUI settings screen.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RedactedConfig {
    pub username: String,
    pub has_password: bool,
    pub base_url: String,
    pub media_origins: Vec<String>,
    pub strict_media_origins: bool,
    pub quality: String,
    pub views: String,
    pub download_location: PathBuf,
    pub token_cache_path: PathBuf,
    pub temp_dir_location: PathBuf,
    pub num_workers: usize,
    pub slides: bool,
    pub audio_only: bool,
    pub audio_format: String,
    pub rate_limit: f64,
    pub api_rate_limit: f64,
    pub enable_pipeline: bool,
    pub enable_jitter: bool,
    pub skip_no_audio: bool,
    pub download_workers_per_lecture: usize,
    pub decrypt_workers_per_lecture: usize,
    pub http_timeout: String,
    pub retry_budget: String,
    pub listen_addr: String,
    pub allow_remote_access: bool,
    pub progress_tracking: ProgressConfig,
    pub watch: WatchConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Config {
    pub username: String,
    pub password: SecretString,
    pub base_url: String,
    pub media_origins: Vec<String>,
    pub strict_media_origins: bool,
    pub quality: String,
    pub views: String,
    pub download_location: PathBuf,
    pub token: SecretString,
    pub token_cache_path: PathBuf,
    pub temp_dir_location: PathBuf,
    /// Deprecated: use downloadWorkersPerLecture for segment concurrency.
    pub num_workers: usize,
    /// Deprecated: slide downloads are unsupported.
    pub slides: bool,
    pub audio_only: bool,
    pub audio_format: String,
    pub rate_limit: f64,
    pub api_rate_limit: f64,
    /// Deprecated: fetching and processing are always pipelined per chunk.
    pub enable_pipeline: bool,
    pub enable_jitter: bool,
    pub skip_no_audio: bool,
    pub download_workers_per_lecture: usize,
    /// Deprecated: there is no independent decrypt pool.
    pub decrypt_workers_per_lecture: usize,
    pub progress_tracking: ProgressConfig,
    pub http_timeout: String,
    pub retry_budget: String,
    /// Deprecated: retained for legacy validation, never used to bind a socket.
    pub listen_addr: String,
    /// Deprecated: cannot enable remote access.
    pub allow_remote_access: bool,
    pub watch: WatchConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            username: String::new(),
            password: SecretString::from(String::new()),
            base_url: String::new(),
            media_origins: Vec::new(),
            strict_media_origins: false,
            quality: "720".to_string(),
            views: "both".to_string(),
            download_location: PathBuf::from("./downloads"),
            token: SecretString::from(String::new()),
            token_cache_path: PathBuf::from(DEFAULT_TOKEN_CACHE_PATH),
            temp_dir_location: PathBuf::from("./temp"),
            num_workers: 5,
            slides: false,
            audio_only: false,
            audio_format: "mp3".to_string(),
            rate_limit: 100.0,
            api_rate_limit: 2.0,
            enable_pipeline: true,
            enable_jitter: true,
            skip_no_audio: false,
            download_workers_per_lecture: 12,
            decrypt_workers_per_lecture: 4,
            progress_tracking: ProgressConfig::default(),
            http_timeout: "10m".to_string(),
            retry_budget: "3m".to_string(),
            listen_addr: "127.0.0.1".to_string(),
            allow_remote_access: false,
            watch: WatchConfig::default(),
        }
    }
}

impl Config {
    /// Loads `config.json` (tolerating missing default path, failing on missing explicit path),
    /// applies defaults + `IMPARTUS_*` env overrides, and validates all fields.
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let mut cfg = Self::load_raw(path)?;
        cfg.apply_env_overrides()?;
        cfg.apply_defaults();
        cfg.validate()?;
        Ok(cfg)
    }

    /// Loads and validates every non-credential setting while allowing missing credentials
    /// or base URL so a native GUI can render its sign-in recovery state cleanly.
    pub fn load_for_gui(path: Option<&Path>) -> Result<Self> {
        let mut cfg = Self::load_raw(path)?;
        cfg.apply_env_overrides()?;
        cfg.apply_defaults();
        cfg.validate_without_credentials()?;
        Ok(cfg)
    }

    fn load_raw(path: Option<&Path>) -> Result<Self> {
        match path {
            Some(explicit) => {
                let raw = fs::read_to_string(explicit)?;
                Ok(serde_json::from_str::<Config>(&raw)?)
            }
            None => {
                let default_path = resolve_default_config_path();
                match fs::read_to_string(&default_path) {
                    Ok(raw) => Ok(serde_json::from_str::<Config>(&raw)?),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
                    Err(e) => Err(e.into()),
                }
            }
        }
    }

    /// Atomically persists configuration to `path` with mode `0600` on Unix.
    /// Never writes cached session bearer tokens into `config.json`.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Ok(existing) = fs::symlink_metadata(path)
            && (existing.file_type().is_symlink() || !existing.is_file())
        {
            return Err(Error::InvalidConfig(
                "refusing to write config over symlink or non-regular file".into(),
            ));
        }
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if parent != Path::new(".") {
            fs::create_dir_all(parent)?;
        }

        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct DiskConfig<'a> {
            username: &'a str,
            password: &'a str,
            base_url: &'a str,
            media_origins: &'a [String],
            strict_media_origins: bool,
            quality: &'a str,
            views: &'a str,
            download_location: &'a Path,
            token_cache_path: &'a Path,
            temp_dir_location: &'a Path,
            #[serde(skip_serializing_if = "Option::is_none")]
            num_workers: Option<usize>,
            #[serde(skip_serializing_if = "Option::is_none")]
            slides: Option<bool>,
            audio_only: bool,
            audio_format: &'a str,
            rate_limit: f64,
            api_rate_limit: f64,
            #[serde(skip_serializing_if = "Option::is_none")]
            enable_pipeline: Option<bool>,
            enable_jitter: bool,
            skip_no_audio: bool,
            download_workers_per_lecture: usize,
            #[serde(skip_serializing_if = "Option::is_none")]
            decrypt_workers_per_lecture: Option<usize>,
            progress_tracking: &'a ProgressConfig,
            http_timeout: &'a str,
            retry_budget: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            listen_addr: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            allow_remote_access: Option<bool>,
            watch: &'a WatchConfig,
        }

        // Don't introduce deprecated keys into new configs, but preserve legacy choices.
        let defaults = Self::default();
        let disk = DiskConfig {
            username: &self.username,
            password: self.password.expose_secret(),
            base_url: &self.base_url,
            media_origins: &self.media_origins,
            strict_media_origins: self.strict_media_origins,
            quality: &self.quality,
            views: &self.views,
            download_location: &self.download_location,
            token_cache_path: &self.token_cache_path,
            temp_dir_location: &self.temp_dir_location,
            num_workers: (self.num_workers != defaults.num_workers).then_some(self.num_workers),
            slides: (self.slides != defaults.slides).then_some(self.slides),
            audio_only: self.audio_only,
            audio_format: &self.audio_format,
            rate_limit: self.rate_limit,
            api_rate_limit: self.api_rate_limit,
            enable_pipeline: (self.enable_pipeline != defaults.enable_pipeline)
                .then_some(self.enable_pipeline),
            enable_jitter: self.enable_jitter,
            skip_no_audio: self.skip_no_audio,
            download_workers_per_lecture: self.download_workers_per_lecture,
            decrypt_workers_per_lecture: (self.decrypt_workers_per_lecture
                != defaults.decrypt_workers_per_lecture)
                .then_some(self.decrypt_workers_per_lecture),
            progress_tracking: &self.progress_tracking,
            http_timeout: &self.http_timeout,
            retry_budget: &self.retry_budget,
            listen_addr: (self.listen_addr != defaults.listen_addr).then_some(&self.listen_addr),
            allow_remote_access: (self.allow_remote_access != defaults.allow_remote_access)
                .then_some(self.allow_remote_access),
            watch: &self.watch,
        };

        let mut bytes = serde_json::to_vec_pretty(&disk)?;
        bytes.push(b'\n');
        let tmp = parent.join(format!(".config.tmp.{}", uuid::Uuid::new_v4()));
        let write_res: Result<()> = (|| {
            #[cfg(unix)]
            {
                use std::io::Write;
                use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
                let mut f = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&tmp)?;
                f.write_all(&bytes)?;
                f.sync_all()?;
                fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
            }
            #[cfg(not(unix))]
            {
                fs::write(&tmp, &bytes)?;
            }
            fs::rename(&tmp, path)?;
            Ok(())
        })();
        if write_res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        write_res
    }

    pub fn redacted(&self) -> RedactedConfig {
        RedactedConfig {
            username: self.username.clone(),
            has_password: !self.password.expose_secret().is_empty(),
            base_url: self.base_url.clone(),
            media_origins: self.media_origins.clone(),
            strict_media_origins: self.strict_media_origins,
            quality: self.quality.clone(),
            views: self.views.clone(),
            download_location: self.download_location.clone(),
            token_cache_path: self.token_cache_path.clone(),
            temp_dir_location: self.temp_dir_location.clone(),
            num_workers: self.num_workers,
            slides: self.slides,
            audio_only: self.audio_only,
            audio_format: self.audio_format.clone(),
            rate_limit: self.rate_limit,
            api_rate_limit: self.api_rate_limit,
            enable_pipeline: self.enable_pipeline,
            enable_jitter: self.enable_jitter,
            skip_no_audio: self.skip_no_audio,
            download_workers_per_lecture: self.download_workers_per_lecture,
            decrypt_workers_per_lecture: self.decrypt_workers_per_lecture,
            http_timeout: self.http_timeout.clone(),
            retry_budget: self.retry_budget.clone(),
            listen_addr: self.listen_addr.clone(),
            allow_remote_access: self.allow_remote_access,
            progress_tracking: self.progress_tracking.clone(),
            watch: self.watch.clone(),
        }
    }

    /// Fills empty/zero fields with defaults and normalizes view aliases.
    pub fn apply_defaults(&mut self) {
        if self.temp_dir_location.as_os_str().is_empty() {
            self.temp_dir_location = PathBuf::from("./temp");
        }
        if self.download_location.as_os_str().is_empty() {
            self.download_location = PathBuf::from("./downloads");
        }
        if self.token_cache_path.to_string_lossy().trim().is_empty() {
            self.token_cache_path = PathBuf::from(DEFAULT_TOKEN_CACHE_PATH);
        }
        if self.quality.trim().is_empty() {
            self.quality = "720".to_string();
        }
        if self.views.trim().is_empty() {
            self.views = "both".to_string();
        } else if let Ok(v) = self.views.parse::<View>() {
            self.views = v.as_str().to_string();
        }
        if self.audio_format.trim().is_empty() {
            self.audio_format = "mp3".to_string();
        }
        if self.num_workers == 0 {
            self.num_workers = 5;
        }
        if self.download_workers_per_lecture == 0 {
            self.download_workers_per_lecture = 12;
        }
        if self.decrypt_workers_per_lecture == 0 {
            self.decrypt_workers_per_lecture = 4;
        }
        if self.rate_limit == 0.0 {
            self.rate_limit = 100.0;
        }
        if self.api_rate_limit == 0.0 {
            self.api_rate_limit = 2.0;
        }
        if self.http_timeout.trim().is_empty() {
            self.http_timeout = "10m".to_string();
        }
        if self.retry_budget.trim().is_empty() {
            self.retry_budget = "3m".to_string();
        }
        if self.listen_addr.trim().is_empty() {
            self.listen_addr = "127.0.0.1".to_string();
        }
        if self.progress_tracking.update_interval.trim().is_empty() {
            self.progress_tracking.update_interval = "2s".to_string();
        }
        if self.progress_tracking.speed_window_size == 0 {
            self.progress_tracking.speed_window_size = 10;
        }
        if self.watch.poll_interval.trim().is_empty() {
            self.watch.poll_interval = "5m".to_string();
        }
        if self.watch.max_lectures_per_cycle == 0 {
            self.watch.max_lectures_per_cycle = 3;
        }
        if self.watch.max_retries == 0 {
            self.watch.max_retries = 3;
        }
        if self.watch.quality.trim().is_empty() {
            self.watch.quality = "144".to_string();
        }
        if self.watch.views.trim().is_empty() {
            self.watch.views = "left".to_string();
        } else if let Ok(v) = self.watch.views.parse::<View>() {
            self.watch.views = v.as_str().to_string();
        }
        if self.watch.audio_format.trim().is_empty() {
            self.watch.audio_format = "mp3".to_string();
        }
        for target in &mut self.watch.targets {
            target.label = target.label.trim().to_string();
        }
    }

    pub fn apply_env_overrides(&mut self) -> Result<()> {
        self.apply_env_overrides_from(|k| env::var(k).ok())
    }

    /// Applies all `IMPARTUS_*` overrides using an injectable lookup (safe in Edition 2024 tests).
    pub fn apply_env_overrides_from<F>(&mut self, lookup: F) -> Result<()>
    where
        F: Fn(&str) -> Option<String>,
    {
        if let Some(v) = lookup("IMPARTUS_USERNAME") {
            self.username = v;
        }
        if let Some(v) = lookup("IMPARTUS_PASSWORD") {
            self.password = SecretString::from(v);
        }
        if let Some(v) = lookup("IMPARTUS_BASE_URL") {
            self.base_url = v;
        }
        if let Some(v) = lookup("IMPARTUS_MEDIA_ORIGINS") {
            self.media_origins = v
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
        if let Some(v) = lookup("IMPARTUS_STRICT_MEDIA_ORIGINS") {
            self.strict_media_origins = parse_go_bool("IMPARTUS_STRICT_MEDIA_ORIGINS", &v)?;
        }
        if let Some(v) = lookup("IMPARTUS_QUALITY") {
            self.quality = v;
        }
        if let Some(v) = lookup("IMPARTUS_VIEWS") {
            self.views = v;
        }
        if let Some(v) = lookup("IMPARTUS_DOWNLOAD_LOCATION") {
            self.download_location = PathBuf::from(v);
        }
        if let Some(v) = lookup("IMPARTUS_TOKEN_CACHE") {
            self.token_cache_path = PathBuf::from(v);
        }
        // IMPARTUS_TEMP_DIR applies first; IMPARTUS_TEMP_DIR_LOCATION overrides it.
        if let Some(v) = lookup("IMPARTUS_TEMP_DIR") {
            self.temp_dir_location = PathBuf::from(v);
        }
        if let Some(v) = lookup("IMPARTUS_TEMP_DIR_LOCATION") {
            self.temp_dir_location = PathBuf::from(v);
        }
        if let Some(v) = lookup("IMPARTUS_AUDIO_FORMAT") {
            self.audio_format = v;
        }
        if let Some(v) = lookup("IMPARTUS_HTTP_TIMEOUT") {
            self.http_timeout = v;
        }
        if let Some(v) = lookup("IMPARTUS_RETRY_BUDGET") {
            self.retry_budget = v;
        }
        if let Some(v) = lookup("IMPARTUS_LISTEN_ADDR") {
            self.listen_addr = v;
        }
        if let Some(v) = lookup("IMPARTUS_AUDIO_ONLY") {
            self.audio_only = parse_go_bool("IMPARTUS_AUDIO_ONLY", &v)?;
        }
        if let Some(v) = lookup("IMPARTUS_SLIDES") {
            self.slides = parse_go_bool("IMPARTUS_SLIDES", &v)?;
        }
        if let Some(v) = lookup("IMPARTUS_SKIP_NO_AUDIO") {
            self.skip_no_audio = parse_go_bool("IMPARTUS_SKIP_NO_AUDIO", &v)?;
        }
        if let Some(v) = lookup("IMPARTUS_ALLOW_REMOTE_ACCESS") {
            self.allow_remote_access = parse_go_bool("IMPARTUS_ALLOW_REMOTE_ACCESS", &v)?;
        }
        if let Some(v) = lookup("IMPARTUS_ENABLE_PIPELINE") {
            self.enable_pipeline = parse_go_bool("IMPARTUS_ENABLE_PIPELINE", &v)?;
        }
        if let Some(v) = lookup("IMPARTUS_ENABLE_JITTER") {
            self.enable_jitter = parse_go_bool("IMPARTUS_ENABLE_JITTER", &v)?;
        }
        if let Some(v) = lookup("IMPARTUS_PROGRESS_TRACKING_ENABLED") {
            self.progress_tracking.enabled =
                parse_go_bool("IMPARTUS_PROGRESS_TRACKING_ENABLED", &v)?;
        }
        if let Some(v) = lookup("IMPARTUS_NUM_WORKERS") {
            self.num_workers = v.trim().parse().map_err(|_| {
                Error::InvalidConfig(format!("invalid IMPARTUS_NUM_WORKERS: {v:?}"))
            })?;
        }
        if let Some(v) = lookup("IMPARTUS_RATE_LIMIT") {
            self.rate_limit = v
                .trim()
                .parse()
                .map_err(|_| Error::InvalidConfig(format!("invalid IMPARTUS_RATE_LIMIT: {v:?}")))?;
        }
        if let Some(v) = lookup("IMPARTUS_API_RATE_LIMIT") {
            self.api_rate_limit = v.trim().parse().map_err(|_| {
                Error::InvalidConfig(format!("invalid IMPARTUS_API_RATE_LIMIT: {v:?}"))
            })?;
        }
        if let Some(v) = lookup("IMPARTUS_WATCH_ENABLED") {
            self.watch.enabled = parse_go_bool("IMPARTUS_WATCH_ENABLED", &v)?;
        }
        if let Some(v) = lookup("IMPARTUS_WATCH_POLL_INTERVAL") {
            self.watch.poll_interval = v;
        }
        if let Some(v) = lookup("IMPARTUS_WATCH_MAX_LECTURES_PER_CYCLE") {
            self.watch.max_lectures_per_cycle = v.trim().parse().map_err(|_| {
                Error::InvalidConfig(format!(
                    "invalid IMPARTUS_WATCH_MAX_LECTURES_PER_CYCLE: {v:?}"
                ))
            })?;
        }
        if let Some(v) = lookup("IMPARTUS_WATCH_MAX_RETRIES") {
            self.watch.max_retries = v.trim().parse().map_err(|_| {
                Error::InvalidConfig(format!("invalid IMPARTUS_WATCH_MAX_RETRIES: {v:?}"))
            })?;
        }
        if let Some(v) = lookup("IMPARTUS_WATCH_QUALITY") {
            self.watch.quality = v;
        }
        if let Some(v) = lookup("IMPARTUS_WATCH_VIEWS") {
            self.watch.views = v;
        }
        if let Some(v) = lookup("IMPARTUS_WATCH_AUDIO_FORMAT") {
            self.watch.audio_format = v;
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        if self.username.trim().is_empty() || self.password.expose_secret().trim().is_empty() {
            return Err(Error::CredentialsRequired);
        }
        validate_base_url(&self.base_url)?;
        self.validate_non_auth_fields()
    }

    /// Validates all non-credential fields; if `base_url` is non-empty, validates it too.
    pub fn validate_without_credentials(&self) -> Result<()> {
        if !self.base_url.trim().is_empty() {
            validate_base_url(&self.base_url)?;
        }
        self.validate_non_auth_fields()
    }

    fn validate_non_auth_fields(&self) -> Result<()> {
        for origin in &self.media_origins {
            validate_origin(origin)?;
        }
        let _: Quality = self.quality.parse()?;
        let _: View = self.views.parse()?;
        if self.audio_only {
            let _: AudioFormat = self.audio_format.parse()?;
        }
        if !(1..=50).contains(&self.num_workers) {
            return Err(Error::InvalidConfig(
                "numWorkers must be between 1 and 50".into(),
            ));
        }
        if !(1..=12).contains(&self.download_workers_per_lecture) {
            return Err(Error::InvalidConfig(
                "downloadWorkersPerLecture must be between 1 and 12".into(),
            ));
        }
        if !(1..=10).contains(&self.decrypt_workers_per_lecture) {
            return Err(Error::InvalidConfig(
                "decryptWorkersPerLecture must be between 1 and 10".into(),
            ));
        }
        if !(0.1..=100.0).contains(&self.rate_limit) {
            return Err(Error::InvalidConfig(
                "rateLimit must be between 0.1 and 100".into(),
            ));
        }
        if !(0.1..=20.0).contains(&self.api_rate_limit) {
            return Err(Error::InvalidConfig(
                "apiRateLimit must be between 0.1 and 20".into(),
            ));
        }
        let http_timeout = parse_go_duration(&self.http_timeout)?;
        if http_timeout < Duration::from_secs(30) || http_timeout > Duration::from_secs(3600) {
            return Err(Error::InvalidConfig(
                "httpTimeout must be between 30s and 60m".into(),
            ));
        }
        let retry_budget = parse_go_duration(&self.retry_budget)?;
        if retry_budget > Duration::from_secs(1800) {
            return Err(Error::InvalidConfig(
                "retryBudget must be between 0s and 30m".into(),
            ));
        }
        if self.progress_tracking.enabled {
            let interval = parse_go_duration(&self.progress_tracking.update_interval)?;
            if interval < Duration::from_millis(500) || interval > Duration::from_secs(10) {
                return Err(Error::InvalidConfig(
                    "progressTracking.updateInterval must be between 500ms and 10s".into(),
                ));
            }
            if !(3..=30).contains(&self.progress_tracking.speed_window_size) {
                return Err(Error::InvalidConfig(
                    "progressTracking.speedWindowSize must be between 3 and 30".into(),
                ));
            }
        }
        if !self.allow_remote_access && !is_loopback_host(self.listen_addr.trim()) {
            return Err(Error::InvalidConfig(
                "non-loopback listenAddr requires allowRemoteAccess=true".into(),
            ));
        }
        if self.watch.enabled {
            let poll = parse_go_duration(&self.watch.poll_interval)?;
            if poll < Duration::from_secs(300) || poll > Duration::from_secs(86_400) {
                return Err(Error::InvalidConfig(
                    "watch.pollInterval must be between 5m and 24h".into(),
                ));
            }
            if self.watch.max_lectures_per_cycle == 0 {
                return Err(Error::InvalidConfig(
                    "watch.maxLecturesPerCycle must be >= 1".into(),
                ));
            }
            if self.watch.max_retries == 0 {
                return Err(Error::InvalidConfig("watch.maxRetries must be >= 1".into()));
            }
            let _: Quality = self.watch.quality.parse()?;
            let _: View = self.watch.views.parse()?;
            let _: AudioFormat = self.watch.audio_format.parse()?;
            if self.watch.targets.is_empty() {
                return Err(Error::InvalidConfig(
                    "watch.targets must contain at least one target when watch is enabled".into(),
                ));
            }
            let mut seen = HashSet::new();
            for t in &self.watch.targets {
                if t.subject_id <= 0 || t.session_id <= 0 {
                    return Err(Error::InvalidConfig(
                        "watch target subjectId and sessionId must be positive".into(),
                    ));
                }
                if !seen.insert((t.subject_id, t.session_id)) {
                    return Err(Error::InvalidConfig(format!(
                        "duplicate watch target subjectId={} sessionId={}",
                        t.subject_id, t.session_id
                    )));
                }
            }
        }
        Ok(())
    }

    pub fn http_timeout_duration(&self) -> Result<Duration> {
        parse_go_duration(&self.http_timeout)
    }

    pub fn retry_budget_duration(&self) -> Result<Duration> {
        parse_go_duration(&self.retry_budget)
    }

    pub fn parsed_view(&self) -> Result<View> {
        self.views.parse()
    }

    pub fn parsed_quality(&self) -> Result<Quality> {
        self.quality.parse()
    }

    pub fn parsed_audio_format(&self) -> Result<AudioFormat> {
        self.audio_format.parse()
    }

    pub fn includes_left(&self) -> bool {
        self.parsed_view()
            .map(|v| v.includes(View::Left))
            .unwrap_or(true)
    }

    pub fn includes_right(&self) -> bool {
        self.parsed_view()
            .map(|v| v.includes(View::Right))
            .unwrap_or(true)
    }
}

fn parse_go_bool(name: &str, raw: &str) -> Result<bool> {
    match raw.trim() {
        "1" | "t" | "T" | "true" | "TRUE" | "True" => Ok(true),
        "0" | "f" | "F" | "false" | "FALSE" | "False" => Ok(false),
        other => Err(Error::InvalidConfig(format!(
            "invalid boolean for {name}: {other:?}"
        ))),
    }
}

/// Parses Go-style duration strings (e.g. `"0s"`, `"500ms"`, `"1.5s"`, `"1h30m"`, `"24h"`)
/// with the results of Go's `time.ParseDuration`, except that signs are rejected.
pub fn parse_go_duration(raw: &str) -> Result<Duration> {
    let invalid = || Error::InvalidConfig(format!("invalid duration: {raw:?}"));
    let overflow = || Error::InvalidConfig(format!("duration overflow: {raw:?}"));
    let within_go_range = |nanos: &u64| *nanos <= GO_MAX_DURATION_NANOS;
    let bytes = raw.trim().as_bytes();
    if bytes == b"0" {
        return Ok(Duration::ZERO);
    }
    if bytes.is_empty() {
        return Err(invalid());
    }
    let mut i = 0;
    let mut total_nanos: u64 = 0;
    while i < bytes.len() {
        let int_start = i;
        let mut value: u64 = 0;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            value = value
                .checked_mul(10)
                .and_then(|v| v.checked_add(u64::from(bytes[i] - b'0')))
                .ok_or_else(overflow)?;
            i += 1;
        }
        let has_int = i > int_start;
        let mut fraction: u64 = 0;
        let mut scale: f64 = 1.0;
        let mut has_fraction = false;
        if i < bytes.len() && bytes[i] == b'.' {
            i += 1;
            let fraction_start = i;
            let mut saturated = false;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                // Like Go, digits past u64 precision are consumed but ignored.
                if !saturated {
                    match fraction
                        .checked_mul(10)
                        .map(|v| v + u64::from(bytes[i] - b'0'))
                        .filter(|&v| v <= GO_MAX_DURATION_NANOS + 1)
                    {
                        Some(next) => {
                            fraction = next;
                            scale *= 10.0;
                        }
                        None => saturated = true,
                    }
                }
                i += 1;
            }
            has_fraction = i > fraction_start;
        }
        if !has_int && !has_fraction {
            return Err(invalid());
        }
        let unit_start = i;
        while i < bytes.len() && bytes[i] != b'.' && !bytes[i].is_ascii_digit() {
            i += 1;
        }
        let unit_nanos = go_duration_unit_nanos(&bytes[unit_start..i])
            .ok_or_else(|| Error::InvalidConfig(format!("invalid duration unit in {raw:?}")))?;
        let mut nanos = value
            .checked_mul(unit_nanos)
            .filter(within_go_range)
            .ok_or_else(overflow)?;
        if fraction > 0 {
            // Go computes the fractional part in float64 and truncates it;
            // doing the same keeps every result identical to Go's.
            let fraction_nanos = (fraction as f64 * (unit_nanos as f64 / scale)) as u64;
            nanos = nanos
                .checked_add(fraction_nanos)
                .filter(within_go_range)
                .ok_or_else(overflow)?;
        }
        total_nanos = total_nanos
            .checked_add(nanos)
            .filter(within_go_range)
            .ok_or_else(overflow)?;
    }
    Ok(Duration::from_nanos(total_nanos))
}

/// Go's `time.Duration` is an `int64` nanosecond count.
const GO_MAX_DURATION_NANOS: u64 = i64::MAX as u64;

fn go_duration_unit_nanos(unit: &[u8]) -> Option<u64> {
    match unit {
        b"ns" => Some(1),
        // "µs" is U+00B5 and "μs" is U+03BC, both accepted by Go.
        b"us" | [0xc2, 0xb5, b's'] | [0xce, 0xbc, b's'] => Some(1_000),
        b"ms" => Some(1_000_000),
        b"s" => Some(1_000_000_000),
        b"m" => Some(60 * 1_000_000_000),
        b"h" => Some(3_600 * 1_000_000_000),
        _ => None,
    }
}

pub fn is_loopback_host(host: &str) -> bool {
    let trimmed = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.');
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    trimmed
        .parse::<IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

pub fn is_loopback_url(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(d)) => d.trim_end_matches('.').eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

pub fn validate_base_url(raw: &str) -> Result<Url> {
    let trimmed = raw.trim();
    let parsed =
        Url::parse(trimmed).map_err(|e| Error::InvalidConfig(format!("invalid baseUrl: {e}")))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(Error::InvalidConfig(
            "baseUrl must not contain userinfo".into(),
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(Error::InvalidConfig(
            "baseUrl must not contain query or fragment".into(),
        ));
    }
    if let Some(segs) = parsed.path_segments() {
        for seg in segs {
            if seg == "." || seg == ".." {
                return Err(Error::InvalidConfig(
                    "baseUrl must not contain dot path segments".into(),
                ));
            }
        }
    }
    match parsed.scheme() {
        "https" => Ok(parsed),
        "http" if is_loopback_url(&parsed) => Ok(parsed),
        _ => Err(Error::InvalidConfig(
            "remote baseUrl must use https (http is allowed only for loopback)".into(),
        )),
    }
}

pub fn validate_origin(raw: &str) -> Result<String> {
    let parsed = validate_base_url(raw)?;
    if parsed.path() != "/" && !parsed.path().is_empty() {
        return Err(Error::InvalidConfig(format!(
            "mediaOrigins entry {raw:?} must be an exact origin without a path"
        )));
    }
    Ok(origin_key(&parsed))
}

pub fn origin_key(url: &Url) -> String {
    let host = match url.host() {
        Some(Host::Domain(d)) => d.trim_end_matches('.').to_ascii_lowercase(),
        Some(Host::Ipv4(ip)) => ip.to_string(),
        Some(Host::Ipv6(ip)) => format!("[{ip}]"),
        None => String::new(),
    };
    match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn deprecated_settings_round_trip_without_populating_new_configs() {
        let dir = crate::test_support::private_tempdir().unwrap();
        let path = dir.path().join("config.json");
        let legacy = serde_json::json!({"slides":true,"numWorkers":9,"enablePipeline":false,
            "decryptWorkersPerLecture":2,"listenAddr":"0.0.0.0","allowRemoteAccess":true});
        Config::default().save(&path).unwrap();
        let fresh: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let mut cfg: Config = serde_json::from_value(legacy.clone()).unwrap();
        cfg.validate_without_credentials().unwrap();
        cfg.save(&path).unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        for (key, value) in legacy.as_object().unwrap() {
            assert!(fresh.get(key).is_none());
            assert_eq!(&saved[key], value);
        }
        cfg.allow_remote_access = false;
        assert!(cfg.validate_without_credentials().is_err());
    }

    #[test]
    fn validates_loopback_ipv6_and_rejects_remote_http_and_userinfo() {
        assert!(validate_base_url("https://a.impartus.com/api").is_ok());
        assert!(validate_base_url("http://localhost:8080/api").is_ok());
        assert!(validate_base_url("http://127.0.0.1:8080/api").is_ok());
        assert!(validate_base_url("http://[::1]:8080/api").is_ok());
        assert!(validate_base_url("http://a.impartus.com/api").is_err());
        assert!(validate_base_url("https://user:pass@a.impartus.com/api").is_err());
        assert!(validate_origin("https://cdn.example.com/path").is_err());
        assert_eq!(
            origin_key(&Url::parse("https://CDN.Example.COM./a/b").unwrap()),
            "https://cdn.example.com"
        );
    }

    #[test]
    fn env_overrides_respect_temp_dir_precedence_and_strict_parsing() {
        let mut cfg = Config::default();
        let map: HashMap<&str, &str> = HashMap::from([
            ("IMPARTUS_USERNAME", "u@example.com"),
            ("IMPARTUS_PASSWORD", "secret"),
            ("IMPARTUS_BASE_URL", "https://a.impartus.com/api"),
            ("IMPARTUS_TEMP_DIR", "/tmp/a"),
            ("IMPARTUS_TEMP_DIR_LOCATION", "/tmp/b"),
            ("IMPARTUS_STRICT_MEDIA_ORIGINS", "true"),
            ("IMPARTUS_ENABLE_PIPELINE", "0"),
            ("IMPARTUS_HTTP_TIMEOUT", "5m"),
            ("IMPARTUS_RETRY_BUDGET", "0s"),
            ("IMPARTUS_NUM_WORKERS", "8"),
        ]);
        cfg.apply_env_overrides_from(|k| map.get(k).map(|s| (*s).to_string()))
            .unwrap();
        cfg.apply_defaults();
        cfg.validate().unwrap();
        assert_eq!(cfg.temp_dir_location, PathBuf::from("/tmp/b"));
        assert!(cfg.strict_media_origins);
        assert!(!cfg.enable_pipeline);
        assert_eq!(cfg.num_workers, 8);
    }

    #[test]
    fn parses_go_durations() {
        assert_eq!(parse_go_duration("0s").unwrap(), Duration::ZERO);
        assert_eq!(
            parse_go_duration("500ms").unwrap(),
            Duration::from_millis(500)
        );
        assert_eq!(
            parse_go_duration("1h30m").unwrap(),
            Duration::from_secs(5400)
        );
        assert!(parse_go_duration("-5s").is_err());
    }

    #[test]
    fn parses_go_duration_units_and_sums() {
        let cases: [(&str, Duration); 11] = [
            ("0", Duration::ZERO),
            (" 30s ", Duration::from_secs(30)),
            ("1ns", Duration::from_nanos(1)),
            ("1us", Duration::from_micros(1)),
            ("1\u{b5}s", Duration::from_micros(1)),
            ("1\u{3bc}s", Duration::from_micros(1)),
            ("2m3s", Duration::from_secs(123)),
            ("1h1h", Duration::from_secs(7_200)),
            ("1h2m3s4ms5us6ns", Duration::new(3_723, 4_005_006)),
            (
                "9223372036854775807ns",
                Duration::from_nanos(i64::MAX as u64),
            ),
            ("2562047h", Duration::from_secs(2_562_047 * 3_600)),
        ];
        for (raw, want) in cases {
            assert_eq!(parse_go_duration(raw).unwrap(), want, "{raw:?}");
        }
    }

    #[test]
    fn parses_fractional_go_durations_like_go() {
        // Expected values come from Go's time.ParseDuration.
        let cases: [(&str, u64); 22] = [
            ("1.5s", 1_500_000_000),
            ("0.5h", 1_800_000_000_000),
            (".5s", 500_000_000),
            ("1.s", 1_000_000_000),
            ("00.5s", 500_000_000),
            ("0.0s", 0),
            ("0.3h", 1_080_000_000_000),
            ("1.0000000001h", 3_600_000_000_360),
            ("2.9999999999h", 10_799_999_999_640),
            ("0.1ns", 0),
            ("1.9ns", 1),
            ("1.1us", 1_100),
            ("1.5\u{b5}s", 1_500),
            ("100.25ms", 100_250_000),
            ("0.000000001s", 1),
            ("1.000000001s", 1_000_000_001),
            ("1.5h30.5m", 7_230_000_000_000),
            ("1.12345678901234567890123s", 1_123_456_789),
            ("0.333333333333333333333h", 1_200_000_000_000),
            ("2562047.788015215h", 9_223_372_036_854_774_000),
            ("153722867.280912930m", 9_223_372_036_854_775_800),
            ("9223372036.854775807s", i64::MAX as u64),
        ];
        for (raw, want) in cases {
            assert_eq!(
                parse_go_duration(raw).unwrap(),
                Duration::from_nanos(want),
                "{raw:?}"
            );
        }
        for raw in [
            "9223372036.854775808s",
            "153722867.2809129305m",
            "2562048.5h",
        ] {
            let err = parse_go_duration(raw).unwrap_err().to_string();
            assert!(err.contains("overflow"), "{raw:?}: {err}");
        }
    }

    #[test]
    fn rejects_malformed_go_durations() {
        for raw in [
            "", "s", "5", "00", "5x", "5S", "+5s", "5s-", "h1", ".", ".s", "1.5", "5s.", "1..5s",
            "-1.5s", "+.5s", "1.5.s",
        ] {
            assert!(
                parse_go_duration(raw).is_err(),
                "{raw:?} should be rejected"
            );
        }
    }

    #[test]
    fn rejects_go_duration_overflow() {
        for raw in [
            "9223372036854775808ns",
            "2562048h",
            "9223372036854775807ns1ns",
            "5124096h",
            "18446744073709551616ns",
            "99999999999999999999999999999ns",
            "99999999999999999999999999999h",
        ] {
            let err = parse_go_duration(raw).unwrap_err().to_string();
            assert!(err.contains("overflow"), "{raw:?}: {err}");
        }
    }
}
