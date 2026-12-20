use reqwest::header::{
    ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue, LOCATION, REFERER, USER_AGENT,
};
use reqwest::redirect::Policy as RedirectPolicy;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::RwLock;
use url::Url;
use zeroize::Zeroizing;

use crate::config::{Config, is_loopback_url, origin_key, validate_base_url, validate_origin};
use crate::crypto::derive_decryption_key;
use crate::error::{Error, Result};
use crate::models::{Course, Lecture, LoginResponse, ParsedPlaylist, StreamInfo};
use crate::retry::{Backoff, Pacer, retry_after, retryable_status, transient_error};
use crate::secrets::{
    ExposeSecret, SecretString, displayable_origin, normalize_bearer_token, redact_credentials,
    redact_token, redact_url, withhold_bearer_from_url,
};
use crate::selection::Quality;

const MAX_REDIRECTS: usize = 10;
const PLAYBACK_KEY_RETRY_BUDGET: std::time::Duration = std::time::Duration::from_secs(15);
const MAX_PLAYLIST_SEGMENTS: usize = 50_000;
pub const MAX_MEDIA_SEGMENT_BYTES: usize = 50 * 1024 * 1024;
pub const MAX_PLAYLIST_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_MASTER_PLAYLIST_BYTES: usize = 1024 * 1024;
pub const MAX_PLAYLIST_LINE_BYTES: usize = 1024 * 1024;
pub const MAX_API_JSON_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_KEY_RESPONSE_BYTES: usize = 1024;

#[derive(Clone)]
pub struct ImpartusClient {
    http: reqwest::Client,
    base_url: Url,
    allowed_origins: Arc<HashSet<String>>,
    strict_media_origins: bool,
    token: Arc<RwLock<Option<SecretString>>>,
    retry_budget: std::time::Duration,
    jitter: bool,
    api_pacer: Arc<Pacer>,
    media_pacer: Arc<Pacer>,
}

impl ImpartusClient {
    pub fn from_config(cfg: &Config) -> Result<Self> {
        let base_url = validate_base_url(&cfg.base_url)?;
        let mut allowed_origins = HashSet::new();
        allowed_origins.insert(origin_key(&base_url));
        for origin in &cfg.media_origins {
            allowed_origins.insert(validate_origin(origin)?);
        }

        let timeout = cfg.http_timeout_duration()?;
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(RedirectPolicy::none())
            .build()
            .map_err(|e| Error::Http(e.to_string()))?;

        Ok(Self {
            http,
            base_url,
            allowed_origins: Arc::new(allowed_origins),
            strict_media_origins: cfg.strict_media_origins,
            token: Arc::new(RwLock::new(None)),
            retry_budget: cfg.retry_budget_duration()?,
            jitter: cfg.enable_jitter,
            api_pacer: Arc::new(Pacer::per_second(cfg.api_rate_limit)),
            media_pacer: Arc::new(Pacer::per_second(cfg.rate_limit)),
        })
    }

    pub async fn is_authenticated(&self) -> bool {
        self.token.read().await.is_some()
    }

    pub async fn logout(&self, token_cache_path: Option<&Path>) -> Result<()> {
        *self.token.write().await = None;
        if let Some(path) = token_cache_path {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// Attempts to authenticate using only an already-configured or cached token without
    /// requiring username/password. Returns `Ok(true)` if a valid session token is active.
    pub async fn try_cached_login(&self, cfg: &Config) -> Result<bool> {
        let direct = normalize_bearer_token(cfg.token.expose_secret());
        if !direct.is_empty() {
            let secret = SecretString::from(direct.to_string());
            if self.validate_token(&secret).await.unwrap_or(false) {
                *self.token.write().await = Some(secret);
                return Ok(true);
            }
        }
        let cache_path = cfg.token_cache_path.clone();
        if let Ok(Some(cached)) = tokio::task::spawn_blocking(move || read_token_cache(&cache_path))
            .await
            .map_err(|e| Error::Http(e.to_string()))?
            && self.validate_token(&cached).await.unwrap_or(false)
        {
            *self.token.write().await = Some(cached);
            return Ok(true);
        }
        Ok(false)
    }

    /// Reuses a valid cached bearer token if present; otherwise signs in via `POST auth/signin`.
    pub async fn login(&self, cfg: &Config) -> Result<()> {
        if self.try_cached_login(cfg).await? {
            return Ok(());
        }
        if cfg.username.trim().is_empty() || cfg.password.expose_secret().trim().is_empty() {
            return Err(Error::CredentialsRequired);
        }
        self.login_with_credentials(&cfg.username, &cfg.password, Some(&cfg.token_cache_path))
            .await
    }

    pub async fn login_with_credentials(
        &self,
        username: &str,
        password: &SecretString,
        token_cache_path: Option<&Path>,
    ) -> Result<()> {
        let url = self.endpoint("auth/signin")?;
        let payload = serde_json::json!({
            "username": username,
            "password": password.expose_secret(),
        });
        let creds = [username, password.expose_secret()];

        self.api_pacer.wait(self.jitter).await;
        let resp = self
            .http
            .post(url)
            .header(ACCEPT, "application/json, text/plain, */*")
            .header(CONTENT_TYPE, "application/json;charset=UTF-8")
            .header(REFERER, "https://bitshyd.impartus.com/login/")
            .header(USER_AGENT, "impartus-downloader")
            .json(&payload)
            .send()
            .await
            .map_err(|e| Error::Http(redact_credentials(&e.without_url().to_string(), &creds)))?;

        let status = resp.status().as_u16();
        if status == 401 || status == 403 {
            return Err(Error::Authentication {
                operation: "login".into(),
                status,
            });
        }
        if status != 200 {
            return Err(Error::Http(format!("login failed with status {status}")));
        }
        let raw = read_body_limited(resp, MAX_API_JSON_BYTES)
            .await
            .map_err(|e| Error::Http(redact_credentials(&e.to_string(), &creds)))?;
        let body: LoginResponse = serde_json::from_slice(&raw).map_err(|e| {
            Error::Http(redact_credentials(
                &format!("invalid login response: {e}"),
                &creds,
            ))
        })?;

        let raw_token = normalize_bearer_token(body.token.expose_secret());
        if raw_token.is_empty() {
            return Err(Error::Authentication {
                operation: "login".into(),
                status,
            });
        }

        let secret = SecretString::from(raw_token.to_string());
        if let Some(cache) = token_cache_path {
            let cache_owned = cache.to_path_buf();
            let secret_clone = secret.clone();
            tokio::task::spawn_blocking(move || write_token_cache(&cache_owned, &secret_clone))
                .await
                .map_err(|e| Error::Http(e.to_string()))??;
        }
        *self.token.write().await = Some(secret);
        Ok(())
    }

    /// Commit a login performed without a cache path, after the caller accepts
    /// the session. The session value never needs to leave the client.
    pub async fn save_cached_login(&self, path: &Path) -> Result<()> {
        let token = self.require_token().await?;
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || write_token_cache(&path, &token))
            .await
            .map_err(|e| Error::Http(e.to_string()))?
    }

    async fn validate_token(&self, token: &SecretString) -> Result<bool> {
        let url = self.endpoint("user/profile")?;
        self.api_pacer.wait(self.jitter).await;
        let resp = self
            .http
            .get(url)
            .headers(auth_headers(token)?)
            .send()
            .await
            .map_err(|e| http_error(e, token))?;
        Ok(resp.status().as_u16() == 200)
    }

    pub async fn get_courses(&self) -> Result<Vec<Course>> {
        let token = self.require_token().await?;
        let url = self.endpoint("subjects")?;
        self.api_pacer.wait(self.jitter).await;
        let resp = self
            .http
            .get(url)
            .headers(auth_headers(&token)?)
            .send()
            .await
            .map_err(|e| http_error(e, &token))?;
        check_auth(&resp, "courses")?;
        read_json(resp, &token).await
    }

    pub async fn get_lectures(&self, subject_id: i64, session_id: i64) -> Result<Vec<Lecture>> {
        let token = self.require_token().await?;
        let url = self.endpoint(&format!("subjects/{subject_id}/lectures/{session_id}"))?;
        self.api_pacer.wait(self.jitter).await;
        let resp = self
            .http
            .get(url)
            .headers(auth_headers(&token)?)
            .send()
            .await
            .map_err(|e| http_error(e, &token))?;
        check_auth(&resp, "lectures")?;
        let mut lectures: Vec<Lecture> = read_json(resp, &token).await?;
        for l in &mut lectures {
            if l.subject_id == 0 {
                l.subject_id = subject_id;
            }
            if l.session_id == 0 {
                l.session_id = session_id;
            }
        }
        Ok(lectures)
    }

    pub async fn get_stream_infos(&self, ttid: i64) -> Result<Vec<StreamInfo>> {
        let token = self.require_token().await?;
        let mut url = self.endpoint("fetchvideo")?;
        url.query_pairs_mut()
            .append_pair("ttid", &ttid.to_string())
            .append_pair("token", normalize_bearer_token(token.expose_secret()))
            .append_pair("type", "index.m3u8");

        let (body, final_url) = self
            .get_media_text(&url, &token, MAX_MASTER_PLAYLIST_BYTES)
            .await?;
        parse_master_playlist(&body, &final_url)
    }

    pub async fn get_parsed_playlist(
        &self,
        stream_url: &str,
        lecture: &Lecture,
    ) -> Result<ParsedPlaylist> {
        let token = self.require_token().await?;
        let parsed_url = Url::parse(stream_url)?;
        let (body, final_url) = self
            .get_media_text(&parsed_url, &token, MAX_PLAYLIST_BYTES)
            .await?;
        parse_media_playlist(&body, &final_url, lecture)
    }

    /// Fetches the master stream list for `lecture`, selects `quality`, and parses its media playlist.
    pub async fn fetch_lecture_playlist(
        &self,
        lecture: &Lecture,
        quality: Quality,
        audio_only: bool,
    ) -> Result<ParsedPlaylist> {
        let streams = self.get_stream_infos(lecture.ttid).await?;
        let selected = select_stream_by_quality(&streams, quality, audio_only)?;
        self.get_parsed_playlist(&selected.url, lecture).await
    }

    /// Fetches and derives the zeroized AES decryption key from an Impartus HLS `#EXT-X-KEY` URI.
    pub async fn fetch_decryption_key(&self, key_url: &str) -> Result<Zeroizing<Vec<u8>>> {
        self.fetch_key_within(key_url, self.retry_budget).await
    }

    /// Like [`Self::fetch_decryption_key`], but a waiting player gives up on
    /// transient failures after 15 seconds of backoff.
    pub async fn fetch_playback_key(&self, key_url: &str) -> Result<Zeroizing<Vec<u8>>> {
        self.fetch_key_within(key_url, self.retry_budget.min(PLAYBACK_KEY_RETRY_BUDGET))
            .await
    }

    async fn fetch_key_within(
        &self,
        key_url: &str,
        budget: std::time::Duration,
    ) -> Result<Zeroizing<Vec<u8>>> {
        let parsed = Url::parse(key_url)?;
        let (raw, _) = self
            .fetch_media_within(&parsed, MAX_KEY_RESPONSE_BYTES, budget)
            .await?;
        derive_decryption_key(&raw)
    }

    /// Fetches one media segment (at most [`MAX_MEDIA_SEGMENT_BYTES`]) while enforcing
    /// `mediaOrigins`, `strictMediaOrigins`, HTTPS downgrade protection, and up to 10
    /// safe redirects.
    pub async fn get_media_bytes(&self, initial_url: &Url) -> Result<Vec<u8>> {
        self.get_media_bytes_limited(initial_url, MAX_MEDIA_SEGMENT_BYTES)
            .await
    }

    /// Fetches media/key bytes enforcing a strict upper byte bound `max_bytes`.
    pub async fn get_media_bytes_limited(
        &self,
        initial_url: &Url,
        max_bytes: usize,
    ) -> Result<Vec<u8>> {
        let (mut body, _) = self.fetch_media(initial_url, max_bytes).await?;
        Ok(std::mem::take(&mut *body))
    }

    /// Returns the body and the URL it was finally served from, so relative
    /// references resolve against the post-redirect location.
    async fn fetch_media(
        &self,
        initial_url: &Url,
        max_bytes: usize,
    ) -> Result<(Zeroizing<Vec<u8>>, Url)> {
        self.fetch_media_within(initial_url, max_bytes, self.retry_budget)
            .await
    }

    async fn fetch_media_within(
        &self,
        initial_url: &Url,
        max_bytes: usize,
        retry_budget: std::time::Duration,
    ) -> Result<(Zeroizing<Vec<u8>>, Url)> {
        let token = self.require_token().await?;
        let mut backoff = Backoff::new(retry_budget, self.jitter);
        let label = |origin: &str| {
            displayable_origin(origin, &token).unwrap_or_else(|| "[redacted origin]".into())
        };
        let initial_origin = origin_key(initial_url);
        let mut current_url = initial_url.clone();
        // Once an unlisted origin has answered, it chose every later hop, so
        // a redirect back to a listed origin must not gain the session.
        let mut touched_unlisted = false;

        for hop in 0..=MAX_REDIRECTS {
            let origin = origin_key(&current_url);
            let is_allowed = !touched_unlisted && self.allowed_origins.contains(&origin);
            touched_unlisted |= !self.allowed_origins.contains(&origin);

            // Runs before the scheme check so an unlisted http:// origin reports
            // the strict policy rather than a generic HTTPS error.
            if !is_allowed && self.strict_media_origins {
                return Err(Error::StrictMediaOriginRefused {
                    origin: label(&origin),
                });
            }
            validate_media_url(&current_url)?;

            let request_url = if is_allowed {
                current_url.clone()
            } else {
                withhold_bearer_from_url(&current_url, &token).ok_or_else(|| {
                    Error::Http(
                        "refused to send a URL carrying the session token to an unlisted media origin"
                            .into(),
                    )
                })?
            };

            let headers = if is_allowed {
                auth_headers(&token)?
            } else {
                HeaderMap::new()
            };
            let resp = loop {
                self.media_pacer.wait(false).await;
                let sent = self
                    .http
                    .get(request_url.clone())
                    .headers(headers.clone())
                    .send()
                    .await;
                let delay = match &sent {
                    Ok(resp) if retryable_status(resp.status().as_u16()) => {
                        backoff.next_delay(retry_after(resp.headers()))
                    }
                    Err(e) if transient_error(e) => backoff.next_delay(None),
                    _ => None,
                };
                match delay {
                    Some(delay) => tokio::time::sleep(delay).await,
                    None => break sent.map_err(|e| http_error(e, &token))?,
                }
            };
            let status = resp.status().as_u16();

            if resp.status().is_redirection() {
                if hop == MAX_REDIRECTS {
                    return Err(Error::Http(format!(
                        "too many redirects fetching {}",
                        redact_token(&redact_url(request_url.as_str()), &token)
                    )));
                }
                let loc = resp
                    .headers()
                    .get(LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| Error::Http("redirect missing Location header".into()))?;
                let next_url = current_url.join(loc)?;
                if current_url.scheme() == "https"
                    && next_url.scheme() == "http"
                    && !is_loopback_url(&next_url)
                {
                    return Err(Error::Http(
                        "refused HTTPS to remote HTTP redirect downgrade".into(),
                    ));
                }
                let next_origin = origin_key(&next_url);
                let next_allowed = self.allowed_origins.contains(&next_origin);
                if is_allowed && !next_allowed {
                    if self.strict_media_origins {
                        return Err(Error::StrictMediaOriginRefused {
                            origin: label(&next_origin),
                        });
                    }
                    return Err(Error::Http(format!(
                        "refused redirect from authorized origin {} to unlisted origin {}",
                        label(&origin),
                        label(&next_origin)
                    )));
                }
                if !is_allowed && !next_allowed && next_origin != initial_origin {
                    return Err(Error::Http(format!(
                        "refused redirect from unlisted origin {} to another unlisted origin {}",
                        label(&origin),
                        label(&next_origin)
                    )));
                }
                current_url = next_url;
                continue;
            }

            if status == 401 || status == 403 {
                if !is_allowed {
                    return Err(Error::UnconfiguredMediaOrigin {
                        origin: label(&origin),
                        status,
                    });
                }
                return Err(Error::Authentication {
                    operation: "media".into(),
                    status,
                });
            }
            if !resp.status().is_success() {
                return Err(Error::Http(format!(
                    "media request to {} failed with status {status}",
                    redact_token(&redact_url(request_url.as_str()), &token)
                )));
            }
            let body = read_body_limited(resp, max_bytes)
                .await
                .map_err(|e| match e {
                    Error::Http(msg) => Error::Http(redact_token(&msg, &token)),
                    other => other,
                })?;
            return Ok((body, current_url));
        }

        Err(Error::Http("exceeded maximum redirects".into()))
    }

    async fn get_media_text(
        &self,
        url: &Url,
        token: &SecretString,
        max_bytes: usize,
    ) -> Result<(String, Url)> {
        let (mut bytes, final_url) =
            self.fetch_media(url, max_bytes)
                .await
                .map_err(|e| match e {
                    Error::Http(msg) => Error::Http(redact_token(&msg, token)),
                    other => other,
                })?;
        let text = String::from_utf8(std::mem::take(&mut *bytes))
            .map_err(|_| Error::PlaylistParse("playlist is not valid UTF-8".into()))?;
        if text
            .lines()
            .any(|line| line.len() > MAX_PLAYLIST_LINE_BYTES)
        {
            return Err(Error::PlaylistParse(format!(
                "playlist line exceeds maximum size of {MAX_PLAYLIST_LINE_BYTES} bytes"
            )));
        }
        Ok((text, final_url))
    }

    async fn require_token(&self) -> Result<SecretString> {
        self.token
            .read()
            .await
            .clone()
            .ok_or(Error::Authentication {
                operation: "request".into(),
                status: 401,
            })
    }

    fn endpoint(&self, rel: &str) -> Result<Url> {
        let mut base = self.base_url.clone();
        if !base.path().ends_with('/') {
            base.set_path(&format!("{}/", base.path()));
        }
        Ok(base.join(rel)?)
    }
}

fn validate_media_url(url: &Url) -> Result<()> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Error::Http("media URL must not contain userinfo".into()));
    }
    match url.scheme() {
        "https" => Ok(()),
        "http" if is_loopback_url(url) => Ok(()),
        _ => Err(Error::Http(
            "remote media URL must use https (http allowed only on loopback)".into(),
        )),
    }
}

fn auth_headers(token: &SecretString) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    let val = HeaderValue::from_str(&format!(
        "Bearer {}",
        normalize_bearer_token(token.expose_secret())
    ))
    .map_err(|e| Error::Http(e.to_string()))?;
    headers.insert(AUTHORIZATION, val);
    Ok(headers)
}

fn check_auth(resp: &reqwest::Response, op: &str) -> Result<()> {
    let status = resp.status().as_u16();
    if status == 401 || status == 403 {
        return Err(Error::Authentication {
            operation: op.into(),
            status,
        });
    }
    if !resp.status().is_success() {
        return Err(Error::Http(format!("{op} failed with status {status}")));
    }
    Ok(())
}

fn http_error(e: reqwest::Error, token: &SecretString) -> Error {
    Error::Http(redact_token(&e.without_url().to_string(), token))
}

/// Reads a response body, refusing more than `max_bytes`. The buffer is
/// zeroized on drop, so a partial key response never lingers in memory.
async fn read_body_limited(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Zeroizing<Vec<u8>>> {
    let too_large = || {
        Error::Http(format!(
            "response exceeds maximum size of {max_bytes} bytes"
        ))
    };
    if resp
        .content_length()
        .is_some_and(|cl| cl > max_bytes as u64)
    {
        return Err(too_large());
    }
    let initial = resp
        .content_length()
        .and_then(|c| usize::try_from(c).ok())
        .unwrap_or(0)
        .max(if max_bytes <= 64 * 1024 { max_bytes } else { 0 })
        .min(max_bytes)
        .min(4 * 1024 * 1024);
    let mut out = Zeroizing::new(Vec::with_capacity(initial));
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| Error::Http(e.without_url().to_string()))?
    {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(too_large());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

async fn read_json<T: serde::de::DeserializeOwned>(
    resp: reqwest::Response,
    token: &SecretString,
) -> Result<T> {
    let body = read_body_limited(resp, MAX_API_JSON_BYTES)
        .await
        .map_err(|e| match e {
            Error::Http(msg) => Error::Http(redact_token(&msg, token)),
            other => other,
        })?;
    serde_json::from_slice(&body).map_err(|e| Error::Http(redact_token(&e.to_string(), token)))
}

/// Parses an HLS master playlist into `(quality, resolved_url)` entries.
/// Supports both `#EXT-X-STREAM-INF:RESOLUTION=WxH` and a `WxH` embedded in the variant URL.
pub fn parse_master_playlist(body: &str, base: &Url) -> Result<Vec<StreamInfo>> {
    let mut streams = Vec::new();
    let mut pending_quality: Option<String> = None;

    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("#EXT-X-STREAM-INF:") {
            pending_quality = extract_resolution_height(line);
        } else if !line.starts_with('#') {
            let resolved = base.join(line)?.to_string();
            let quality = pending_quality
                .take()
                .or_else(|| extract_url_resolution_height(&resolved));
            if let Some(q) = quality {
                streams.push(StreamInfo {
                    quality: q,
                    url: resolved,
                });
            }
        }
    }
    if streams.is_empty() {
        return Err(Error::NoStreams);
    }
    Ok(streams)
}

/// Selects a stream matching `quality` (with `audio_only` preferring `"144"` and `"450"` matching `"480"`).
pub fn select_stream_by_quality(
    streams: &[StreamInfo],
    requested: Quality,
    audio_only: bool,
) -> Result<&StreamInfo> {
    if streams.is_empty() {
        return Err(Error::NoStreams);
    }
    let target = if audio_only { Quality::P144 } else { requested };
    let target_str = target.as_str();
    if let Some(found) = streams.iter().find(|s| s.quality == target_str) {
        return Ok(found);
    }
    if target == Quality::P450
        && let Some(found) = streams.iter().find(|s| s.quality == "480")
    {
        return Ok(found);
    }
    if audio_only {
        return Ok(&streams[0]);
    }
    let available: Vec<String> = streams.iter().map(|s| s.quality.clone()).collect();
    Err(Error::QualityUnavailable {
        requested: target_str.to_string(),
        available,
    })
}

fn extract_resolution_height(line: &str) -> Option<String> {
    let marker = "RESOLUTION=";
    let start = line.find(marker)? + marker.len();
    let rest = &line[start..];
    let token = rest.split(',').next()?;
    let (_, height) = token.split_once('x')?;
    let h = height.trim();
    if !h.is_empty() && h.chars().all(|c| c.is_ascii_digit()) {
        Some(h.to_string())
    } else {
        None
    }
}

fn extract_url_resolution_height(url: &str) -> Option<String> {
    let bytes = url.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let w_start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'x' || bytes[i] == b'X') && i > w_start {
                let h_start = i + 1;
                let mut j = h_start;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                if j > h_start {
                    return Some(url[h_start..j].to_string());
                }
            }
        } else {
            i += 1;
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SegmentKeyState {
    Unset,
    Clear,
    Encrypted(String),
}

/// Parses a media playlist, splitting dual-camera views on exact `#EXT-X-DISCONTINUITY`,
/// validating `#EXT-X-KEY` (METHOD/IV/no key rotation/no mixed clear+encrypted), and
/// clamping negative `#EXTINF` durations to `0.0`.
pub fn parse_media_playlist(body: &str, base: &Url, lecture: &Lecture) -> Result<ParsedPlaylist> {
    let mut active_key: Option<String> = None;
    let mut active_method_is_none = true;
    let mut committed_key = SegmentKeyState::Unset;

    let mut first_view_urls = Vec::new();
    let mut second_view_urls = Vec::new();
    let mut first_durations = Vec::new();
    let mut second_durations = Vec::new();
    let mut is_first_view = true;
    let mut pending_duration = 0.0f64;

    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("#EXT-X-KEY") {
            let rest = line.strip_prefix("#EXT-X-KEY:").ok_or_else(|| {
                Error::PlaylistParse("invalid playlist key: malformed EXT-X-KEY tag".into())
            })?;
            let mut attrs = parse_hls_attributes(rest)?;
            let method = attrs
                .remove("METHOD")
                .map(|m| m.trim().to_ascii_uppercase());
            match method.as_deref() {
                Some("NONE") => {
                    active_method_is_none = true;
                    active_key = None;
                }
                Some("AES-128") | Some("ENCRYPTION") | None => {
                    if let Some(iv) = attrs.remove("IV") {
                        validate_playlist_key_iv(&iv)?;
                    }
                    let raw_uri = attrs.remove("URI").ok_or_else(|| {
                        Error::PlaylistParse(
                            "invalid playlist key: encrypted key has no URI".into(),
                        )
                    })?;
                    let raw_uri = raw_uri.trim();
                    if raw_uri.is_empty() {
                        return Err(Error::PlaylistParse(
                            "invalid playlist key: empty URI".into(),
                        ));
                    }
                    let resolved = base.join(raw_uri).map_err(|_| {
                        Error::PlaylistParse("invalid playlist key: malformed URI".into())
                    })?;
                    validate_media_url(&resolved)?;
                    active_method_is_none = false;
                    active_key = Some(resolved.to_string());
                }
                Some(_) => {
                    return Err(Error::PlaylistParse(
                        "unsupported HLS encryption method: only AES-128 is supported".into(),
                    ));
                }
            }
        } else if line == "#EXT-X-DISCONTINUITY" {
            is_first_view = false;
        } else if let Some(rest) = line.strip_prefix("#EXTINF:") {
            let d = rest
                .split(',')
                .next()
                .and_then(|s| s.trim().parse::<f64>().ok())
                .unwrap_or(0.0);
            pending_duration = if d.is_finite() && d > 0.0 { d } else { 0.0 };
        } else if !line.starts_with('#') {
            if first_view_urls.len() + second_view_urls.len() >= MAX_PLAYLIST_SEGMENTS {
                return Err(Error::PlaylistParse(
                    "playlist exceeds maximum segment limit".into(),
                ));
            }
            let seg_state = if active_method_is_none {
                SegmentKeyState::Clear
            } else {
                SegmentKeyState::Encrypted(active_key.clone().unwrap_or_default())
            };
            match &committed_key {
                SegmentKeyState::Unset => committed_key = seg_state,
                existing if *existing != seg_state => {
                    return Err(Error::PlaylistParse(
                        "playlist mixes clear/encrypted segments or rotates encryption keys".into(),
                    ));
                }
                _ => {}
            }

            let resolved = base.join(line)?;
            validate_media_url(&resolved)?;
            if is_first_view {
                first_view_urls.push(resolved.to_string());
                first_durations.push(pending_duration);
            } else {
                second_view_urls.push(resolved.to_string());
                second_durations.push(pending_duration);
            }
            pending_duration = 0.0;
        }
    }

    let key_url = match committed_key {
        SegmentKeyState::Encrypted(u) => Some(u),
        SegmentKeyState::Clear | SegmentKeyState::Unset => None,
    };

    Ok(ParsedPlaylist {
        key_url,
        title: lecture.topic.clone(),
        has_multiple_views: !second_view_urls.is_empty(),
        first_view_urls,
        second_view_urls,
        first_durations,
        second_durations,
        id: lecture.ttid,
        institute_id: lecture.institute_id,
        subject_id: lecture.subject_id,
        session_id: lecture.session_id,
        seq_no: lecture.seq_no,
    })
}

/// Parses an HLS attribute list. Names are upper-cased; a repeated name, an
/// empty name, a stray quote, or a quoted value not followed by a comma is an
/// error, so an ambiguous key line cannot be read two ways.
fn parse_hls_attributes(list: &str) -> Result<std::collections::HashMap<String, String>> {
    let malformed =
        || Error::PlaylistParse("invalid playlist key: malformed attribute list".into());
    let bytes = list.as_bytes();
    let skip_blanks = |mut i: usize| {
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
            i += 1;
        }
        i
    };
    let mut attrs = std::collections::HashMap::new();
    let mut i = skip_blanks(0);
    while i < bytes.len() {
        let eq = list[i..].find('=').ok_or_else(malformed)?;
        let name = list[i..i + eq].trim().to_ascii_uppercase();
        if name.is_empty() || name.contains([',', '"']) {
            return Err(malformed());
        }
        let value_start = i + eq + 1;
        let quoted = skip_blanks(value_start);
        let (value, next) = if quoted < bytes.len() && bytes[quoted] == b'"' {
            let close = list[quoted + 1..].find('"').ok_or_else(|| {
                Error::PlaylistParse("invalid playlist key: unterminated quoted attribute".into())
            })?;
            let value = list[quoted + 1..quoted + 1 + close].to_string();
            let next = skip_blanks(quoted + close + 2);
            if next < bytes.len() && bytes[next] != b',' {
                return Err(malformed());
            }
            (value, next)
        } else {
            let comma = list[value_start..]
                .find(',')
                .map_or(bytes.len(), |c| value_start + c);
            let value = list[value_start..comma].trim();
            if value.contains('"') {
                return Err(malformed());
            }
            (value.to_string(), comma)
        };
        if attrs.insert(name, value).is_some() {
            return Err(Error::PlaylistParse(
                "invalid playlist key: repeated attribute".into(),
            ));
        }
        i = next;
        if i < bytes.len() && bytes[i] == b',' {
            i += 1;
        }
        i = skip_blanks(i);
    }
    Ok(attrs)
}

/// Accepts only a zero IV written as an HLS hexadecimal integer (`0x`/`0X`, at
/// most 128 bits). Upstream text is never echoed.
fn validate_playlist_key_iv(iv: &str) -> Result<()> {
    let trimmed = iv.trim();
    let digits = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .filter(|d| !d.is_empty() && d.len() <= 32 && d.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| Error::PlaylistParse("invalid playlist key: malformed IV".into()))?;
    if digits.bytes().any(|b| b != b'0') {
        return Err(Error::PlaylistParse(
            "unsupported HLS key IV: only a zero IV is supported".into(),
        ));
    }
    Ok(())
}

fn read_token_cache(path: &Path) -> Result<Option<SecretString>> {
    #[cfg(unix)]
    {
        use std::io::Read;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut opts = fs::OpenOptions::new();
        opts.read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
        let mut file = match opts.open(path) {
            Ok(f) => f,
            Err(_) => return Ok(None),
        };
        let meta = match file.metadata() {
            Ok(m) => m,
            Err(_) => return Ok(None),
        };
        if !meta.is_file() || (meta.permissions().mode() & 0o077 != 0) {
            return Ok(None);
        }
        let mut raw = String::new();
        if file.read_to_string(&mut raw).is_err() {
            return Ok(None);
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            Ok(None)
        } else {
            Ok(Some(SecretString::from(trimmed.to_string())))
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(None)
    }
}

fn write_token_cache(path: &Path, token: &SecretString) -> Result<()> {
    if cfg!(not(unix)) {
        // Without an owner-only DACL the cache would be readable by other
        // local accounts, so non-Unix builds keep the session in memory only.
        let _ = (path, token);
        return Ok(());
    }
    if let Ok(existing) = fs::symlink_metadata(path)
        && (existing.file_type().is_symlink() || !existing.is_file())
    {
        return Err(Error::InvalidConfig(
            "refusing to write token cache over symlink or non-regular file".into(),
        ));
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if parent != Path::new(".") {
        prepare_token_cache_dir(parent)?;
    }
    let tmp = parent.join(format!(".token.tmp.{}", uuid::Uuid::new_v4()));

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
            f.write_all(token.expose_secret().as_bytes())?;
            f.sync_all()?;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
            let meta = fs::symlink_metadata(&tmp)?;
            if meta.permissions().mode() & 0o777 != 0o600 {
                return Err(Error::InvalidConfig(
                    "failed to enforce 0600 permissions on token cache".into(),
                ));
            }
        }
        fs::rename(&tmp, path)?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_res
}

/// Creates a missing token-cache directory at 0700 and refuses one that is a
/// symlink, owned by another user, or writable by group or others, since
/// anyone who can write there can swap or plant the cache file. Read access
/// alone is tolerated: the file itself is 0600.
#[cfg(unix)]
fn prepare_token_cache_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    let meta = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
            fs::symlink_metadata(dir)?
        }
        Err(err) => return Err(err.into()),
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(Error::InvalidConfig(format!(
            "token cache directory is not a real directory: {}",
            dir.display()
        )));
    }
    // SAFETY: `geteuid` has no preconditions and always succeeds.
    if meta.uid() != unsafe { libc::geteuid() } {
        return Err(Error::InvalidConfig(format!(
            "token cache directory {} must be owned by the current user",
            dir.display()
        )));
    }
    let group_may_write = meta.mode() & 0o020 != 0 && !is_user_private_group(meta.gid());
    if meta.mode() & 0o002 != 0 || group_may_write {
        return Err(Error::InvalidConfig(format!(
            "token cache directory {} must not be writable by group or others (chmod 700)",
            dir.display()
        )));
    }
    Ok(())
}

/// A user private group (umask 002 setups on Debian and Ubuntu) is the
/// caller's own group and shares the login name, so group write adds no one.
#[cfg(unix)]
fn is_user_private_group(gid: u32) -> bool {
    use std::ffi::CStr;
    // SAFETY: `getegid` and `geteuid` have no preconditions and always succeed.
    let (egid, euid) = unsafe { (libc::getegid(), libc::geteuid()) };
    if gid != egid {
        return false;
    }
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    // SAFETY: zeroed passwd/group structs are valid out-parameters, and each
    // call writes strings only into `buf`, whose length it is given.
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut pwd_out = std::ptr::null_mut();
        if libc::getpwuid_r(euid, &mut pwd, buf.as_mut_ptr(), buf.len(), &mut pwd_out) != 0
            || pwd_out.is_null()
        {
            return false;
        }
        let user = CStr::from_ptr(pwd.pw_name).to_owned();
        let mut grp: libc::group = std::mem::zeroed();
        let mut grp_out = std::ptr::null_mut();
        if libc::getgrgid_r(gid, &mut grp, buf.as_mut_ptr(), buf.len(), &mut grp_out) != 0
            || grp_out.is_null()
        {
            return false;
        }
        CStr::from_ptr(grp.gr_name) == user.as_c_str()
    }
}

#[cfg(not(unix))]
fn prepare_token_cache_dir(_dir: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn master_playlist_parses_stream_inf_and_bare_url_resolutions() {
        let base = Url::parse("https://a.impartus.com/api/fetchvideo?ttid=1").unwrap();
        let m3u8 = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=1280x720\n720p/index.m3u8\nhttps://cdn.impartus.com/streams/854x450/index.m3u8\n";
        let streams = parse_master_playlist(m3u8, &base).unwrap();
        assert_eq!(streams.len(), 2);
        assert_eq!(streams[0].quality, "720");
        assert_eq!(streams[1].quality, "450");
        assert_eq!(
            select_stream_by_quality(&streams, Quality::P720, false)
                .unwrap()
                .quality,
            "720"
        );
    }

    #[test]
    fn media_playlist_splits_exact_discontinuity_and_ignores_discontinuity_sequence() {
        let base = Url::parse("https://a.impartus.com/streams/index.m3u8").unwrap();
        let lec = Lecture {
            ttid: 42,
            topic: "Intro".into(),
            ..Default::default()
        };
        let m3u8 = "\
#EXTM3U
#EXT-X-DISCONTINUITY-SEQUENCE:0
#EXT-X-KEY:METHOD=AES-128,URI=\"https://a.impartus.com/key/42\",IV=0x00000000000000000000000000000000
#EXTINF:10.5,
seg0.ts
#EXT-X-DISCONTINUITY
#EXTINF:9.25,
seg1.ts
#EXT-X-ENDLIST
";
        let parsed = parse_media_playlist(m3u8, &base, &lec).unwrap();
        assert_eq!(
            parsed.key_url.as_deref(),
            Some("https://a.impartus.com/key/42")
        );
        assert!(parsed.has_multiple_views);
        assert_eq!(parsed.first_view_urls.len(), 1);
        assert_eq!(parsed.second_view_urls.len(), 1);
        assert_eq!(parsed.first_durations, vec![10.5]);
        assert_eq!(parsed.second_durations, vec![9.25]);
    }

    #[test]
    fn media_playlist_rejects_key_rotation_and_nonzero_iv() {
        let base = Url::parse("https://a.impartus.com/streams/index.m3u8").unwrap();
        let lec = Lecture::default();

        let rotated = "\
#EXTM3U
#EXT-X-KEY:METHOD=AES-128,URI=\"https://a.impartus.com/k1\"
seg0.ts
#EXT-X-KEY:METHOD=AES-128,URI=\"https://a.impartus.com/k2\"
seg1.ts
";
        assert!(parse_media_playlist(rotated, &base, &lec).is_err());

        let nonzero_iv = "\
#EXTM3U
#EXT-X-KEY:METHOD=AES-128,URI=\"https://a.impartus.com/k1\",IV=0x00000000000000000000000000000001
seg0.ts
";
        assert!(parse_media_playlist(nonzero_iv, &base, &lec).is_err());
    }

    fn lecture_for_tests() -> Lecture {
        serde_json::from_value(serde_json::json!({"ttid": 1, "topic": "t", "seqNo": 1})).unwrap()
    }

    #[test]
    fn malformed_key_tags_never_read_as_clear() {
        let base = Url::parse("https://a.impartus.com/p/index.m3u8").unwrap();
        for tag in [
            "#EXT-X-KEY",
            "#EXT-X-KEY METHOD=AES-128,URI=\"k\"",
            "#EXT-X-KEYMETHOD=AES-128",
            "#EXT-X-KEY:METHOD=AES-128,METHOD=NONE,URI=\"k\"",
            "#EXT-X-KEY:METHOD=AES-128,URI=\"\"",
            "#EXT-X-KEY:METHOD=AES-128,URI=\"k\"IV=0x0",
            "#EXT-X-KEY:METHOD=AES-128,URI=k\"",
            "#EXT-X-KEY:METHOD=AES-128,URI=\"k\",IV=00000000",
            "#EXT-X-KEY:METHOD=AES-128,URI=\"k\",IV=0xZZ",
        ] {
            let body = format!("#EXTM3U\n{tag}\n#EXTINF:1,\nseg.ts\n");
            assert!(
                parse_media_playlist(&body, &base, &lecture_for_tests()).is_err(),
                "{tag}"
            );
        }
        let ok = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128, URI = \"k,1\" ,IV=0X0\n#EXTINF:1,\nseg.ts\n";
        let parsed = parse_media_playlist(ok, &base, &lecture_for_tests()).unwrap();
        assert_eq!(
            parsed.key_url.as_deref(),
            Some("https://a.impartus.com/p/k,1")
        );
    }

    #[test]
    fn key_errors_do_not_echo_upstream_values() {
        let base = Url::parse("https://a.impartus.com/p/index.m3u8").unwrap();
        for tag in [
            "#EXT-X-KEY:METHOD=SECRET-tok_abc,URI=\"k\"",
            "#EXT-X-KEY:METHOD=AES-128,URI=\"k\",IV=0x01tok",
            "#EXT-X-KEY:METHOD=AES-128,URI=\"k\",IV=0x1",
        ] {
            let body = format!("#EXTM3U\n{tag}\n#EXTINF:1,\nseg.ts\n");
            let err = parse_media_playlist(&body, &base, &lecture_for_tests())
                .unwrap_err()
                .to_string();
            assert!(!err.contains("tok") && !err.contains("0x1"), "{err}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn token_cache_creates_a_private_parent_and_refuses_unsafe_ones() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::test_support::private_tempdir().unwrap();
        let token = SecretString::from("tok_cache_dir".to_string());
        let mode = |p: &Path| fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777;

        let nested = dir.path().join("a").join("b");
        write_token_cache(&nested.join("token"), &token).unwrap();
        assert_eq!(mode(&dir.path().join("a")), 0o700);
        assert_eq!(mode(&nested), 0o700);
        assert_eq!(mode(&nested.join("token")), 0o600);

        for open in [0o702, 0o777, 0o1777] {
            let shared = dir.path().join(format!("shared-{open:o}"));
            fs::create_dir(&shared).unwrap();
            fs::set_permissions(&shared, fs::Permissions::from_mode(open)).unwrap();
            let err = write_token_cache(&shared.join("token"), &token)
                .unwrap_err()
                .to_string();
            assert!(err.contains("group or others"), "{open:o}: {err}");
            assert_eq!(fs::read_dir(&shared).unwrap().count(), 0);
        }

        // SAFETY: `getegid` has no preconditions and always succeeds.
        let private_group = is_user_private_group(unsafe { libc::getegid() });
        for group_write in [0o720, 0o770, 0o775] {
            let shared = dir.path().join(format!("group-{group_write:o}"));
            fs::create_dir(&shared).unwrap();
            fs::set_permissions(&shared, fs::Permissions::from_mode(group_write)).unwrap();
            let result = write_token_cache(&shared.join("token"), &token);
            assert_eq!(result.is_ok(), private_group, "{group_write:o}: {result:?}");
        }

        let readable = dir.path().join("readable");
        fs::create_dir(&readable).unwrap();
        fs::set_permissions(&readable, fs::Permissions::from_mode(0o755)).unwrap();
        write_token_cache(&readable.join("token"), &token).unwrap();
        assert_eq!(mode(&readable), 0o755);

        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&nested, &link).unwrap();
        let err = write_token_cache(&link.join("token2"), &token)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a real directory"), "{err}");
        assert!(!nested.join("token2").exists());

        // SAFETY: `geteuid` has no preconditions and always succeeds.
        if unsafe { libc::geteuid() } != 0 {
            let err = write_token_cache(Path::new("/impartus-token-cache-test"), &token)
                .unwrap_err()
                .to_string();
            assert!(err.contains("owned by the current user"), "{err}");
        }
    }
}
