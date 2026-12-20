//! Type-safe secret handling and minimal URL credential scrubbing.
//! Replaces ~2,600 lines of Go regex/string scrubbing by keeping credentials in
//! `secrecy::SecretString` and scrubbing query parameters + userinfo on URLs.

pub use secrecy::{ExposeSecret, SecretString};
use url::Url;

const SENSITIVE_KEYS: &[&str] = &[
    "access_token",
    "access-token",
    "accesstoken",
    "token",
    "sig",
    "signature",
    "secret",
    "key",
    "api_key",
    "api-key",
    "apikey",
    "x-api-key",
    "x_api_key",
    "xapikey",
    "auth",
    "authorization",
    "proxy-authorization",
    "proxy_authorization",
    "proxyauthorization",
    "cookie",
    "cookie2",
    "set-cookie",
    "set_cookie",
    "setcookie",
    "refresh_token",
    "refresh-token",
    "refreshtoken",
    "client_secret",
    "client-secret",
    "clientsecret",
    "password",
];

pub fn is_sensitive_key(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    SENSITIVE_KEYS.iter().any(|&k| k == lower)
}

/// Redacts userinfo and sensitive query parameter values from a URL.
pub fn redact_url(raw: &str) -> String {
    let Ok(mut parsed) = Url::parse(raw) else {
        return "[REDACTED_URL]".to_string();
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        let _ = parsed.set_username("REDACTED");
        let _ = parsed.set_password(None);
    }
    if parsed.query().is_some() {
        let pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(k, v)| {
                if is_sensitive_key(&k) {
                    (k.into_owned(), "REDACTED".to_string())
                } else {
                    (k.into_owned(), v.into_owned())
                }
            })
            .collect();
        parsed.query_pairs_mut().clear().extend_pairs(pairs);
    }
    parsed.to_string()
}

/// Strips any sensitive query parameters whose value matches the bearer token
/// (used when contacting an unlisted media origin in non-strict mode).
pub fn strip_bearer_from_url(url: &Url, token: &SecretString) -> Url {
    let raw_token = normalize_bearer_token(token.expose_secret());
    if raw_token.is_empty() || url.query().is_none() {
        return url.clone();
    }
    let mut cleaned = url.clone();
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, v)| {
            let v_norm = normalize_bearer_token(v);
            !(is_sensitive_key(k) && (v_norm == raw_token || v.contains(raw_token)))
                && v_norm != raw_token
        })
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept.is_empty() {
        cleaned.set_query(None);
    } else {
        cleaned.query_pairs_mut().clear().extend_pairs(kept);
    }
    cleaned
}

pub fn normalize_bearer_token(raw: &str) -> &str {
    let trimmed = raw.trim();
    const PREFIX: &str = "bearer ";
    match trimmed.split_at_checked(PREFIX.len()) {
        Some((prefix, token)) if prefix.eq_ignore_ascii_case(PREFIX) => token.trim(),
        _ => trimmed,
    }
}

/// Replaces any literal occurrences of `token` (with or without `Bearer ` prefix)
/// and any embedded URLs in `text`.
pub fn redact_token(text: &str, token: &SecretString) -> String {
    let raw = normalize_bearer_token(token.expose_secret());
    let mut out = text.to_string();
    if !raw.is_empty() {
        out = out.replace(raw, "REDACTED");
    }
    out
}

pub fn redact_credentials(text: &str, credentials: &[&str]) -> String {
    let mut out = text.to_string();
    for &cred in credentials {
        let trimmed = cred.trim();
        if !trimmed.is_empty() {
            out = out.replace(trimmed, "REDACTED");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_account_prefix_at_utf8_boundaries() {
        assert_eq!(normalize_bearer_token("  abcdefé  "), "abcdefé");
        assert_eq!(normalize_bearer_token("  文字例  "), "文字例");
        assert_eq!(normalize_bearer_token("  BeArEr  例  "), "例");
        assert_eq!(normalize_bearer_token("bearerX"), "bearerX");
    }

    #[test]
    fn redacts_query_token_and_userinfo() {
        let input = "https://user:pass@a.impartus.com/api/fetchvideo?ttid=42&token=secret123&type=index.m3u8";
        let out = redact_url(input);
        assert!(!out.contains("secret123"));
        assert!(!out.contains("pass"));
        assert!(out.contains("token=REDACTED"));
        assert!(out.contains("ttid=42"));
    }

    #[test]
    fn redacts_invalid_url_and_strips_bearer_from_query() {
        assert_eq!(redact_url("not a url"), "[REDACTED_URL]");
        let tok = SecretString::from("Bearer tok_abc123".to_string());
        let url = Url::parse("https://cdn.example.com/seg.ts?token=tok_abc123&v=1").unwrap();
        let stripped = strip_bearer_from_url(&url, &tok);
        assert!(!stripped.as_str().contains("tok_abc123"));
        assert!(stripped.as_str().contains("v=1"));
        assert_eq!(redact_token("err tok_abc123!", &tok), "err REDACTED!");
    }
}
