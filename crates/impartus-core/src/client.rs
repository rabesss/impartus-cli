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
use crate::secrets::{
    ExposeSecret, SecretString, normalize_bearer_token, redact_credentials, redact_token,
    redact_url, strip_bearer_from_url,
};
use crate::selection::Quality;

const MAX_REDIRECTS: usize = 10;
const MAX_PLAYLIST_SEGMENTS: usize = 50_000;

#[derive(Clone)]
pub struct ImpartusClient {
    http: reqwest::Client,
    base_url: Url,
    allowed_origins: Arc<HashSet<String>>,
    strict_media_origins: bool,
    token: Arc<RwLock<Option<SecretString>>>,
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
        {
            if self.validate_token(&cached).await.unwrap_or(false) {
                *self.token.write().await = Some(cached);
                return Ok(true);
            }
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
            .map_err(|e| Error::Http(redact_credentials(&e.to_string(), &creds)))?;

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
        let body: LoginResponse = resp.json().await.map_err(|e| {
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
        let resp = self
            .http
            .get(url)
            .headers(auth_headers(token)?)
            .send()
            .await
            .map_err(|e| Error::Http(redact_token(&e.to_string(), token)))?;
        Ok(resp.status().as_u16() == 200)
    }

    pub async fn get_courses(&self) -> Result<Vec<Course>> {
        let token = self.require_token().await?;
        let url = self.endpoint("subjects")?;
        let resp = self
            .http
            .get(url)
            .headers(auth_headers(&token)?)
            .send()
            .await
            .map_err(|e| Error::Http(redact_token(&e.to_string(), &token)))?;
        check_auth(&resp, "courses")?;
        resp.json::<Vec<Course>>()
            .await
            .map_err(|e| Error::Http(redact_token(&e.to_string(), &token)))
    }

    pub async fn get_lectures(&self, subject_id: i64, session_id: i64) -> Result<Vec<Lecture>> {
        let token = self.require_token().await?;
        let url = self.endpoint(&format!("subjects/{subject_id}/lectures/{session_id}"))?;
        let resp = self
            .http
            .get(url)
            .headers(auth_headers(&token)?)
            .send()
            .await
            .map_err(|e| Error::Http(redact_token(&e.to_string(), &token)))?;
        check_auth(&resp, "lectures")?;
        let mut lectures = resp
            .json::<Vec<Lecture>>()
            .await
            .map_err(|e| Error::Http(redact_token(&e.to_string(), &token)))?;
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

        let body = self.get_media_text(&url, &token).await?;
        parse_master_playlist(&body, &url)
    }

    pub async fn get_parsed_playlist(
        &self,
        stream_url: &str,
        lecture: &Lecture,
    ) -> Result<ParsedPlaylist> {
        let token = self.require_token().await?;
        let parsed_url = Url::parse(stream_url)?;
        let body = self.get_media_text(&parsed_url, &token).await?;
        parse_media_playlist(&body, &parsed_url, lecture)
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
        let parsed = Url::parse(key_url)?;
        let raw = self.get_media_bytes_limited(&parsed, 1024).await?;
        derive_decryption_key(&raw)
    }

    /// Fetches media/key bytes while enforcing `mediaOrigins`, `strictMediaOrigins`,
    /// HTTPS downgrade protection, and up to 10 safe redirects.
    pub async fn get_media_bytes(&self, initial_url: &Url) -> Result<Vec<u8>> {
        self.get_media_bytes_limited(initial_url, usize::MAX).await
    }

    /// Fetches media/key bytes enforcing a strict upper byte bound `max_bytes`.
    pub async fn get_media_bytes_limited(
        &self,
        initial_url: &Url,
        max_bytes: usize,
    ) -> Result<Vec<u8>> {
        let token = self.require_token().await?;
        let mut current_url = initial_url.clone();

        for hop in 0..=MAX_REDIRECTS {
            validate_media_url(&current_url)?;
            let origin = origin_key(&current_url);
            let is_allowed = self.allowed_origins.contains(&origin);

            if !is_allowed && self.strict_media_origins {
                return Err(Error::StrictMediaOriginRefused { origin });
            }

            let request_url = if is_allowed {
                current_url.clone()
            } else {
                strip_bearer_from_url(&current_url, &token)
            };

            let mut req = self.http.get(request_url.clone());
            if is_allowed {
                req = req.headers(auth_headers(&token)?);
            }

            let mut resp = req
                .send()
                .await
                .map_err(|e| Error::Http(redact_token(&e.to_string(), &token)))?;
            let status = resp.status().as_u16();

            if resp.status().is_redirection() {
                if hop == MAX_REDIRECTS {
                    return Err(Error::Http(format!(
                        "too many redirects fetching {}",
                        redact_url(request_url.as_str())
                    )));
                }
                let loc = resp
                    .headers()
                    .get(LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| Error::Http("redirect missing Location header".into()))?;
                let next_url = current_url.join(loc)?;
                // Block HTTPS -> remote HTTP downgrade
                if current_url.scheme() == "https"
                    && next_url.scheme() == "http"
                    && !is_loopback_url(&next_url)
                {
                    return Err(Error::Http(
                        "refused HTTPS to remote HTTP redirect downgrade".into(),
                    ));
                }
                let next_origin = origin_key(&next_url);
                if is_allowed && !self.allowed_origins.contains(&next_origin) {
                    if self.strict_media_origins {
                        return Err(Error::StrictMediaOriginRefused {
                            origin: next_origin,
                        });
                    }
                    return Err(Error::Http(format!(
                        "refused redirect from authorized origin {origin} to unlisted origin {next_origin}"
                    )));
                }
                current_url = next_url;
                continue;
            }

            if status == 401 || status == 403 {
                if !is_allowed {
                    return Err(Error::UnconfiguredMediaOrigin { origin, status });
                }
                return Err(Error::Authentication {
                    operation: "media".into(),
                    status,
                });
            }
            if !resp.status().is_success() {
                return Err(Error::Http(format!(
                    "media request to {} failed with status {status}",
                    redact_url(request_url.as_str())
                )));
            }
            if let Some(cl) = resp.content_length() {
                if cl > max_bytes as u64 {
                    return Err(Error::Http(format!(
                        "media response exceeds maximum size of {max_bytes} bytes"
                    )));
                }
            }
            let cap = resp
                .content_length()
                .and_then(|c| usize::try_from(c).ok())
                .map(|c| c.min(max_bytes).min(4 * 1024 * 1024))
                .unwrap_or(0);
            let mut out = Vec::with_capacity(cap);
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| Error::Http(redact_token(&e.to_string(), &token)))?
            {
                if out.len().saturating_add(chunk.len()) > max_bytes {
                    return Err(Error::Http(format!(
                        "media response exceeds maximum size of {max_bytes} bytes"
                    )));
                }
                out.extend_from_slice(&chunk);
            }
            return Ok(out);
        }

        Err(Error::Http("exceeded maximum redirects".into()))
    }

    async fn get_media_text(&self, url: &Url, token: &SecretString) -> Result<String> {
        let bytes = self.get_media_bytes(url).await.map_err(|e| match e {
            Error::Http(msg) => Error::Http(redact_token(&msg, token)),
            other => other,
        })?;
        String::from_utf8(bytes).map_err(|e| Error::PlaylistParse(e.to_string()))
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

/// Parses an HLS master playlist into `(quality, resolved_url)` entries.
/// Supports both `#EXT-X-STREAM-INF:RESOLUTION=WxH` and Go-style URL-embedded `WxH`.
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
    if target == Quality::P450 {
        if let Some(found) = streams.iter().find(|s| s.quality == "480") {
            return Ok(found);
        }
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
        if let Some(rest) = line.strip_prefix("#EXT-X-KEY:") {
            let (method, uri, iv) = parse_hls_key_attrs(rest)?;
            if let Some(iv_val) = iv {
                if !is_zero_iv(&iv_val) {
                    return Err(Error::PlaylistParse(format!(
                        "unsupported non-zero EXT-X-KEY IV: {iv_val}"
                    )));
                }
            }
            match method.as_deref() {
                Some("NONE") => {
                    active_method_is_none = true;
                    active_key = None;
                }
                Some("AES-128") | Some("ENCRYPTION") | None => {
                    let raw_uri = uri.ok_or_else(|| {
                        Error::PlaylistParse("encrypted EXT-X-KEY missing URI".into())
                    })?;
                    let resolved = base.join(&raw_uri)?;
                    validate_media_url(&resolved)?;
                    active_method_is_none = false;
                    active_key = Some(resolved.to_string());
                }
                Some(other) => {
                    return Err(Error::PlaylistParse(format!(
                        "unsupported EXT-X-KEY METHOD={other}"
                    )));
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

fn parse_hls_key_attrs(attrs: &str) -> Result<(Option<String>, Option<String>, Option<String>)> {
    let mut method = None;
    let mut uri = None;
    let mut iv = None;
    let bytes = attrs.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] == b',' || bytes[i].is_ascii_whitespace()) {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let k_start = i;
        while i < bytes.len() && bytes[i] != b'=' {
            i += 1;
        }
        if i >= bytes.len() {
            return Err(Error::PlaylistParse(
                "malformed EXT-X-KEY attributes".into(),
            ));
        }
        let key = attrs[k_start..i].trim().to_ascii_uppercase();
        i += 1; // skip '='
        let val = if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let v_start = i;
            while i < bytes.len() && bytes[i] != b'"' {
                i += 1;
            }
            if i >= bytes.len() {
                return Err(Error::PlaylistParse(
                    "unterminated quoted EXT-X-KEY value".into(),
                ));
            }
            let s = attrs[v_start..i].to_string();
            i += 1; // skip closing '"'
            s
        } else {
            let v_start = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            attrs[v_start..i].trim().to_string()
        };

        match key.as_str() {
            "METHOD" => method = Some(val.to_ascii_uppercase()),
            "URI" => uri = Some(val),
            "IV" => iv = Some(val),
            _ => {}
        }
    }
    Ok((method, uri, iv))
}

fn is_zero_iv(iv: &str) -> bool {
    let stripped = iv
        .trim()
        .strip_prefix("0x")
        .or_else(|| iv.trim().strip_prefix("0X"))
        .unwrap_or(iv.trim());
    !stripped.is_empty() && stripped.chars().all(|c| c == '0')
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
        let meta = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(_) => return Ok(None),
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Ok(None);
        }
        let raw = match fs::read_to_string(path) {
            Ok(r) => r,
            Err(_) => return Ok(None),
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            Ok(None)
        } else {
            Ok(Some(SecretString::from(trimmed.to_string())))
        }
    }
}

fn write_token_cache(path: &Path, token: &SecretString) -> Result<()> {
    if let Ok(existing) = fs::symlink_metadata(path) {
        if existing.file_type().is_symlink() || !existing.is_file() {
            return Err(Error::InvalidConfig(
                "refusing to write token cache over symlink or non-regular file".into(),
            ));
        }
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if parent != Path::new(".") {
        fs::create_dir_all(parent)?;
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
        #[cfg(not(unix))]
        {
            fs::write(&tmp, token.expose_secret().as_bytes())?;
        }
        fs::rename(&tmp, path)?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_res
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
}
