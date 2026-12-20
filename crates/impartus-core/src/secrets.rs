//! Type-safe secret handling and minimal URL credential scrubbing.
//! Credentials stay in `secrecy::SecretString`; URLs lose query parameters and
//! userinfo.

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

pub fn normalize_bearer_token(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bearer "))
    {
        trimmed[7..].trim()
    } else {
        trimmed
    }
}

const MAX_TOKEN_VARIANT_INPUT: usize = 4 * 1024;
const MAX_SCAN_INPUT: usize = 64 * 1024;
const MAX_PERCENT_DECODE_DEPTH: usize = 3;

/// Spellings of `token` that a URL, header or diagnostic can carry: raw,
/// with and without a `Bearer` scheme, percent-encoded up to twice,
/// JSON-escaped, whole-value base64/base64url, and hex in either case.
/// Longest first, so a short spelling never consumes part of a longer one.
fn token_variants(token: &SecretString) -> Vec<String> {
    use base64::Engine as _;
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};

    let trimmed = token.expose_secret().trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let bare = normalize_bearer_token(trimmed);
    let mut bases = vec![trimmed.to_string(), bare.to_string()];
    if trimmed.len() > MAX_TOKEN_VARIANT_INPUT {
        bases.dedup();
        return bases;
    }
    for scheme in ["Bearer ", "bearer ", "BEARER "] {
        bases.push(format!("{scheme}{bare}"));
    }
    let mut encoded_bases = Vec::new();
    for base in &bases {
        for engine in [&STANDARD, &STANDARD_NO_PAD, &URL_SAFE, &URL_SAFE_NO_PAD] {
            encoded_bases.push(engine.encode(base.as_bytes()));
        }
        let hex: String = base.bytes().map(|b| format!("{b:02x}")).collect();
        encoded_bases.push(hex.to_ascii_uppercase());
        encoded_bases.push(hex);
    }
    let mut out: Vec<String> = Vec::new();
    let mut frontier: Vec<String> = bases.into_iter().chain(encoded_bases).collect();
    for depth in 0..=2 {
        let mut next = Vec::new();
        for value in frontier {
            if value.is_empty() || out.contains(&value) {
                continue;
            }
            if depth < 2 {
                next.push(query_escape(&value));
                next.push(path_escape(&value));
                next.push(full_percent_encode(&value));
                next.push(json_escape(&value));
            }
            out.push(value);
        }
        frontier = next;
    }
    out.sort_by_key(|v| std::cmp::Reverse(v.len()));
    out.dedup();
    out
}

fn query_escape(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

fn path_escape(value: &str) -> String {
    const SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'.')
        .remove(b'_')
        .remove(b'~');
    percent_encoding::utf8_percent_encode(value, SET).to_string()
}

fn full_percent_encode(value: &str) -> String {
    value.bytes().map(|b| format!("%{b:02X}")).collect()
}

fn json_escape(value: &str) -> String {
    let quoted = serde_json::to_string(value).unwrap_or_default();
    quoted
        .get(1..quoted.len().saturating_sub(1))
        .unwrap_or_default()
        .to_string()
}

fn percent_decode_once(value: &str) -> Option<String> {
    if !value.contains('%') {
        return None;
    }
    let decoded = percent_encoding::percent_decode_str(value)
        .decode_utf8_lossy()
        .into_owned();
    (decoded != value).then_some(decoded)
}

/// Reports whether `value` carries any spelling of `token`, including inside
/// percent-encoded layers.
pub fn contains_token_representation(value: &str, token: &SecretString) -> bool {
    let variants = token_variants(token);
    if variants.is_empty() || value.is_empty() {
        return false;
    }
    let bare = normalize_bearer_token(token.expose_secret());
    let mut view = value.to_string();
    for _ in 0..=MAX_PERCENT_DECODE_DEPTH {
        if variants.iter().any(|v| view.contains(v.as_str()))
            || (!bare.is_empty() && view.contains(bare))
        {
            return true;
        }
        match percent_decode_once(&view) {
            Some(next) => view = next,
            None => return false,
        }
    }
    true
}

/// Removes every spelling of `token` from `text`. A value too large to scan,
/// or one that still carries the token after the bounded decode, collapses to
/// a single marker instead of leaking.
pub fn redact_token(text: &str, token: &SecretString) -> String {
    let variants = token_variants(token);
    if variants.is_empty() || text.is_empty() {
        return text.to_string();
    }
    if text.len() > MAX_SCAN_INPUT {
        return "REDACTED".to_string();
    }
    let mut out = text.to_string();
    for variant in &variants {
        out = out.replace(variant.as_str(), "REDACTED");
    }
    if contains_token_representation(&out, token) {
        return "REDACTED".to_string();
    }
    out
}

/// Prepares a URL on an unlisted origin to be requested without the bearer.
/// Only query parameters that carry the token are removed; every other
/// parameter keeps its bytes, order and `&`/`;` separator, since a CDN
/// signature may cover the exact query. Fails closed when the token remains
/// anywhere else in the URL (path, host, fragment), because those cannot be
/// rewritten without changing the destination.
pub fn withhold_bearer_from_url(url: &Url, token: &SecretString) -> Option<Url> {
    let mut out = url.clone();
    if let Some(query) = url.query() {
        let mut kept = String::with_capacity(query.len());
        let mut removed = false;
        let mut kept_any = false;
        let mut start = 0;
        let bytes = query.as_bytes();
        for i in 0..=bytes.len() {
            if i < bytes.len() && bytes[i] != b'&' && bytes[i] != b';' {
                continue;
            }
            let param = &query[start..i];
            if contains_token_representation(param, token) {
                removed = true;
            } else {
                if kept_any {
                    kept.push(char::from(bytes[start - 1]));
                }
                kept.push_str(param);
                kept_any = true;
            }
            start = i + 1;
        }
        if removed {
            out.set_query(if kept.is_empty() { None } else { Some(&kept) });
        }
    }
    // Hosts are lowercased when parsed, so compare case-insensitively too.
    if contains_token_representation(out.as_str(), token)
        || contains_token_representation(&out.as_str().to_ascii_lowercase(), &lowercase(token))
    {
        return None;
    }
    Some(out)
}

fn lowercase(token: &SecretString) -> SecretString {
    SecretString::from(token.expose_secret().to_ascii_lowercase())
}

/// An origin for an error message, or `None` when echoing it would leak the
/// bearer (for example a token placed in a hostname label).
pub fn displayable_origin(origin: &str, token: &SecretString) -> Option<String> {
    (!contains_token_representation(origin, token)
        && !contains_token_representation(&origin.to_ascii_lowercase(), &lowercase(token)))
    .then(|| origin.to_string())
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
    fn redacts_query_token_and_userinfo() {
        let input = "https://user:pass@a.impartus.com/api/fetchvideo?ttid=42&token=secret123&type=index.m3u8";
        let out = redact_url(input);
        assert!(!out.contains("secret123"));
        assert!(!out.contains("pass"));
        assert!(out.contains("token=REDACTED"));
        assert!(out.contains("ttid=42"));
    }

    #[test]
    fn normalizes_bearer_tokens_with_unicode_boundaries() {
        // Byte 7 falls inside a code point for both inputs; prefix detection
        // must not slice at a non-UTF-8 boundary.
        assert_eq!(normalize_bearer_token("日本語"), "日本語");
        assert_eq!(normalize_bearer_token("ÉÉÉÉÉÉÉx"), "ÉÉÉÉÉÉÉx");
        assert_eq!(normalize_bearer_token("Bearer tok_abc"), "tok_abc");
        assert_eq!(normalize_bearer_token("  bearer   tok_abc  "), "tok_abc");
        assert_eq!(normalize_bearer_token("Bearer "), "Bearer");

        let unicode = SecretString::from(" 日本語 ".to_string());
        let url =
            Url::parse("https://cdn.example.com/seg.ts?token=%E6%97%A5%E6%9C%AC%E8%AA%9E&v=1")
                .unwrap();
        let stripped = withhold_bearer_from_url(&url, &unicode).unwrap();
        assert!(!stripped.as_str().contains("token="));
        assert!(stripped.as_str().contains("v=1"));
        assert_eq!(
            redact_token(
                "error Bearer tok_abc",
                &SecretString::from("bearer tok_abc".to_string())
            ),
            "error REDACTED"
        );
    }

    #[test]
    fn redacts_invalid_url_and_strips_bearer_from_query() {
        assert_eq!(redact_url("not a url"), "[REDACTED_URL]");
        let tok = SecretString::from("Bearer tok_abc123".to_string());
        let url = Url::parse("https://cdn.example.com/seg.ts?token=tok_abc123&v=1").unwrap();
        let stripped = withhold_bearer_from_url(&url, &tok).unwrap();
        assert!(!stripped.as_str().contains("tok_abc123"));
        assert!(stripped.as_str().contains("v=1"));
        assert_eq!(redact_token("err tok_abc123!", &tok), "err REDACTED!");
    }

    #[test]
    fn withholding_keeps_signed_query_bytes_and_separators() {
        let tok = SecretString::from("tok_abc123".to_string());
        let url = Url::parse(
            "https://cdn.example.com/seg.ts?Signature=a%2fb~c%20d&token=tok_abc123;Expires=1",
        )
        .unwrap();
        let out = withhold_bearer_from_url(&url, &tok).unwrap();
        assert_eq!(out.query(), Some("Signature=a%2fb~c%20d;Expires=1"));
    }

    #[test]
    fn withholding_removes_encoded_and_nested_token_parameters() {
        use base64::Engine as _;
        let tok = SecretString::from("tok_abc123".to_string());
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("Bearer tok_abc123");
        for query in [
            "next=https%3A%2F%2Fx%3Ftoken%3Dtok_abc123&v=1".to_string(),
            "a=tok%5Fabc123&v=1".to_string(),
            format!("auth={b64}&v=1"),
        ] {
            let url = Url::parse(&format!("https://cdn.example.com/seg.ts?{query}")).unwrap();
            let out = withhold_bearer_from_url(&url, &tok).unwrap();
            assert_eq!(out.query(), Some("v=1"), "{query}");
        }
    }

    #[test]
    fn mixed_case_tokens_in_hosts_are_caught() {
        let token = SecretString::from("Tok_AbC123".to_string());
        let url = Url::parse("https://Tok_AbC123.cdn.example/seg.ts").unwrap();
        assert_eq!(url.host_str(), Some("tok_abc123.cdn.example"));
        assert!(withhold_bearer_from_url(&url, &token).is_none());
        assert!(displayable_origin("https://tok_abc123.cdn.example", &token).is_none());
    }

    #[test]
    fn withholding_fails_closed_outside_the_query() {
        let tok = SecretString::from("tok_abc123".to_string());
        for raw in [
            "https://cdn.example.com/media/tok_abc123/seg.ts",
            "https://tok_abc123.cdn.example.com/seg.ts",
            "https://cdn.example.com/seg.ts#tok_abc123",
            "https://cdn.example.com/media/tok%5Fabc123/seg.ts",
        ] {
            let url = Url::parse(raw).unwrap();
            assert!(withhold_bearer_from_url(&url, &tok).is_none(), "{raw}");
        }
    }

    #[test]
    fn redaction_covers_encoded_spellings() {
        use base64::Engine as _;
        let tok = SecretString::from("Bearer tok/abc+123".to_string());
        let b64 = base64::engine::general_purpose::STANDARD.encode("tok/abc+123");
        for text in [
            "GET /x?t=tok%2Fabc%2B123 failed".to_string(),
            "GET /x?t=tok%252Fabc%252B123 failed".to_string(),
            format!("header {b64} rejected"),
            r#"{"token":"tok\/abc+123"}"#.to_string(),
        ] {
            let out = redact_token(&text, &tok);
            assert!(
                !contains_token_representation(&out, &tok),
                "{text} -> {out}"
            );
        }
        assert!(displayable_origin("https://tok%2Fabc%2B123.example.com", &tok).is_none());
        assert_eq!(
            displayable_origin("https://cdn.example.com", &tok).as_deref(),
            Some("https://cdn.example.com")
        );
    }

    #[test]
    fn hex_encoded_tokens_are_caught() {
        let tok = SecretString::from("Tok_AbC123".to_string());
        let lower: String = "Tok_AbC123".bytes().map(|b| format!("{b:02x}")).collect();
        let upper = lower.to_ascii_uppercase();

        assert!(displayable_origin(&format!("https://{lower}.cdn.example"), &tok).is_none());
        let host = Url::parse(&format!("https://{upper}.cdn.example/seg.ts")).unwrap();
        assert!(withhold_bearer_from_url(&host, &tok).is_none());

        let query = Url::parse(&format!("https://cdn.example.com/seg.ts?h={upper}&v=1")).unwrap();
        let out = withhold_bearer_from_url(&query, &tok).unwrap();
        assert_eq!(out.query(), Some("v=1"));

        let text = format!("GET /x/{lower}/{upper} failed");
        assert_eq!(redact_token(&text, &tok), "GET /x/REDACTED/REDACTED failed");
    }
}
