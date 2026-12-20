//! Version-1 NDJSON event stream and boundary credential scrubbing.

use chrono::{DateTime, Utc};
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::Write;
use std::sync::Mutex;

use crate::artifact::Manifest;
use crate::error::{Error, Result};
use crate::secrets::{is_sensitive_key, redact_url};

pub const SCHEMA_VERSION: i32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventType {
    #[serde(rename = "job.started")]
    JobStarted,
    #[serde(rename = "lecture.started")]
    LectureStarted,
    #[serde(rename = "lecture.progress")]
    LectureProgress,
    #[serde(rename = "lecture.completed")]
    LectureCompleted,
    #[serde(rename = "lecture.failed")]
    LectureFailed,
    #[serde(rename = "job.completed")]
    JobCompleted,
    #[serde(rename = "job.failed")]
    JobFailed,
    #[serde(rename = "job.canceled")]
    JobCanceled,
}

impl EventType {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::JobCompleted | Self::JobFailed | Self::JobCanceled
        )
    }

    pub fn requires_artifact_id(self) -> bool {
        matches!(
            self,
            Self::LectureStarted
                | Self::LectureProgress
                | Self::LectureCompleted
                | Self::LectureFailed
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventTarget {
    pub subject_id: i64,
    pub session_id: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
}

fn is_zero(v: &i64) -> bool {
    *v == 0
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventLecture {
    pub ttid: i64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub seq_no: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub topic: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    pub schema_version: i32,
    #[serde(rename = "event")]
    pub event_type: EventType,
    pub job_id: String,
    pub command: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
    pub timestamp: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<EventTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lecture: Option<EventLecture>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub artifact_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<Manifest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<Manifest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

impl Event {
    pub fn new(
        event_type: EventType,
        job_id: impl Into<String>,
        command: impl Into<String>,
    ) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            event_type,
            job_id: job_id.into(),
            command: command.into(),
            status: String::new(),
            timestamp: Utc::now(),
            target: None,
            lecture: None,
            artifact_id: String::new(),
            artifact: None,
            artifacts: Vec::new(),
            outputs: Vec::new(),
            details: None,
            error: String::new(),
        }
    }

    pub fn failure(
        job_id: impl Into<String>,
        command: impl Into<String>,
        msg: &str,
        at: DateTime<Utc>,
    ) -> Self {
        let trimmed = msg.trim();
        let error = if trimmed.is_empty() {
            "operation failed".to_string()
        } else {
            scrub_text(trimmed)
        };
        let mut ev = Self::new(EventType::JobFailed, job_id, command);
        ev.status = "failed".into();
        ev.timestamp = at;
        ev.error = error;
        ev
    }

    pub fn cancellation(
        job_id: impl Into<String>,
        command: impl Into<String>,
        msg: &str,
        at: DateTime<Utc>,
    ) -> Self {
        let trimmed = msg.trim();
        let error = if trimmed.is_empty() {
            "operation canceled".to_string()
        } else {
            scrub_text(trimmed)
        };
        let mut ev = Self::new(EventType::JobCanceled, job_id, command);
        ev.status = "canceled".into();
        ev.timestamp = at;
        ev.error = error;
        ev
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(Error::InvalidSelection(format!(
                "unsupported event schemaVersion {}",
                self.schema_version
            )));
        }
        if self.job_id.trim().is_empty() {
            return Err(Error::InvalidSelection("event jobId is required".into()));
        }
        if self.command.trim().is_empty() {
            return Err(Error::InvalidSelection("event command is required".into()));
        }
        if self.event_type.requires_artifact_id() && self.artifact_id.trim().is_empty() {
            return Err(Error::InvalidSelection(
                "lecture event requires non-empty artifactId".into(),
            ));
        }
        Ok(())
    }
}

/// Words that name a credential. A diagnostic that assigns one is dropped
/// whole: inferring where a quoted, multiline, or combined value ends is unsafe.
fn credential_label(word: &str) -> bool {
    is_sensitive_key(word)
        || matches!(
            word.to_ascii_lowercase().as_str(),
            "basic"
                | "bearer"
                | "passwd"
                | "pwd"
                | "username"
                | "jwt"
                | "sessionid"
                | "sessiontoken"
                | "idtoken"
        )
}

const MAX_SCRUB_INPUT_BYTES: usize = 64 * 1024;

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~' | '+' | '/' | '=')
}

/// True when a credential label is used as a label rather than as a word in
/// prose: `token=...`, `"password": ...`, `X-Api-Key: ...`, `Bearer abc`, or
/// `Basic dXNlcjpw`. Lecture titles such as "Public Key Cryptography" or
/// messages such as "username and password are required" are kept.
fn assigns_credential(label: &str, after: &str) -> bool {
    let trimmed = after.trim_start_matches(|c: char| c.is_whitespace() || c == '"' || c == '\'');
    if trimmed.starts_with('=') || trimmed.starts_with(':') {
        return true;
    }
    let lower = label.to_ascii_lowercase();
    if lower != "bearer" && lower != "basic" {
        return false;
    }
    if !after.starts_with(|c: char| c.is_whitespace()) {
        return false;
    }
    let value: String = after
        .trim_start()
        .trim_start_matches(['"', '\''])
        .chars()
        .take_while(|c| is_token_char(*c))
        .collect();
    if value.is_empty() {
        return false;
    }
    lower == "bearer"
        || value.chars().skip(1).any(|c| {
            c.is_ascii_digit() || c.is_ascii_uppercase() || matches!(c, '+' | '/' | '=' | '_')
        })
}

const PERCENT_DECODE_PASSES: usize = 2;

/// Scrubs free-form diagnostics before NDJSON emission or durable storage.
/// The text is dropped whole when it, or a percent-decoded view of it, assigns
/// a credential.
pub fn scrub_text(input: &str) -> String {
    if input.len() > MAX_SCRUB_INPUT_BYTES {
        return "REDACTED".into();
    }
    let Some(out) = scrub_view(input) else {
        return "REDACTED".into();
    };
    let mut view = input.to_string();
    for _ in 0..PERCENT_DECODE_PASSES {
        let decoded = percent_decode_str(&view).decode_utf8_lossy().into_owned();
        if decoded == view {
            break;
        }
        if scrub_view(&decoded).is_none() {
            return "REDACTED".into();
        }
        view = decoded;
    }
    out
}

fn scrub_view(input: &str) -> Option<String> {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.char_indices().peekable();
    while let Some((idx, ch)) = chars.peek().copied() {
        let rest = &input[idx..];
        if rest.starts_with("http://") || rest.starts_with("https://") {
            let end = rest
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '>' | ',')
                })
                .unwrap_or(rest.len());
            let raw_url = &rest[..end];
            out.push_str(&redact_url(raw_url));
            let target = idx + end;
            while let Some(&(next_idx, _)) = chars.peek() {
                if next_idx < target {
                    chars.next();
                } else {
                    break;
                }
            }
            continue;
        }
        // Split on punctuation too: X-Api-Key, IMPARTUS_PASSWORD, JSON
        // assignments, and whitespace-separated headers all use this path.
        if ch.is_ascii_alphanumeric() {
            let end = rest
                .find(|c: char| !c.is_ascii_alphanumeric())
                .unwrap_or(rest.len());
            let word = &rest[..end];
            if credential_label(word) && assigns_credential(word, &rest[end..]) {
                return None;
            }
            out.push_str(word);
            while chars.peek().is_some_and(|(i, _)| *i < idx + end) {
                chars.next();
            }
            continue;
        }
        out.push(ch);
        chars.next();
    }
    Some(out)
}

/// Recursively scrubs sensitive JSON object members and embedded URL/bearer secrets.
pub fn scrub_json_value(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, mut value) in std::mem::take(map) {
                if key == "sessionId" && value.is_i64() {
                    // Public numeric lecture identity, not a session credential.
                    map.insert(key, value);
                    continue;
                }
                if credential_label(key.trim()) {
                    // Keep only the safe field name, never its nested keys,
                    // numbers or values.
                    map.insert(key, Value::String("REDACTED".into()));
                    continue;
                }
                let safe_key = scrub_text(&key);
                if safe_key != key {
                    value = Value::String("REDACTED".into());
                } else {
                    scrub_json_value(&mut value);
                }
                map.insert(safe_key, value);
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                scrub_json_value(item);
            }
        }
        Value::String(s) => {
            *s = scrub_text(s);
        }
        _ => {}
    }
}

struct WriterState<W: Write> {
    writer: W,
    terminal_attempted: bool,
    terminal_emitted: bool,
}

/// Thread-safe NDJSON event writer enforcing single-terminal semantics and
/// boundary credential scrubbing.
pub struct EventWriter<W: Write> {
    inner: Mutex<WriterState<W>>,
}

impl<W: Write> EventWriter<W> {
    pub fn new(writer: W) -> Self {
        Self {
            inner: Mutex::new(WriterState {
                writer,
                terminal_attempted: false,
                terminal_emitted: false,
            }),
        }
    }

    pub fn emit(&self, mut event: Event) -> Result<()> {
        if event.schema_version == 0 {
            event.schema_version = SCHEMA_VERSION;
        }
        event.validate()?;

        let mut guard = self
            .inner
            .lock()
            .map_err(|_| Error::InvalidConfig("event writer mutex poisoned".into()))?;
        if guard.terminal_attempted {
            return Err(Error::TerminalEventAlreadyEmitted);
        }

        let is_terminal = event.event_type.is_terminal();
        if is_terminal {
            guard.terminal_attempted = true;
        }

        let mut json_val = serde_json::to_value(&event)?;
        scrub_json_value(&mut json_val);
        let line = serde_json::to_string(&json_val)?;

        guard.writer.write_all(line.as_bytes())?;
        guard.writer.write_all(b"\n")?;
        guard.writer.flush()?;

        if is_terminal {
            guard.terminal_emitted = true;
        }
        Ok(())
    }

    pub fn terminal_emitted(&self) -> bool {
        self.inner
            .lock()
            .map(|g| g.terminal_emitted)
            .unwrap_or(false)
    }

    pub fn into_inner(self) -> Result<W> {
        self.inner
            .into_inner()
            .map(|s| s.writer)
            .map_err(|_| Error::InvalidConfig("event writer mutex poisoned".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn emits_v1_ndjson_with_boundary_scrubbing_and_single_terminal() {
        let writer = EventWriter::new(Vec::<u8>::new());

        let mut started = Event::new(EventType::JobStarted, "job-1", "download");
        started.details = Some(json!({
            "authorization": "Bearer secret_abc",
            "nested": { "password": "hunter2", "url": "https://a.impartus.com/video?token=tok123&ttid=42" },
            "note": "Authorization Bearer tok_xyz failed"
        }));
        writer.emit(started).unwrap();

        let done = Event::new(EventType::JobCompleted, "job-1", "download");
        writer.emit(done).unwrap();
        assert!(writer.terminal_emitted());

        // Second terminal or post-terminal event must fail.
        let extra = Event::failure("job-1", "download", "late", Utc::now());
        assert!(matches!(
            writer.emit(extra),
            Err(Error::TerminalEventAlreadyEmitted)
        ));

        let buf = writer.into_inner().unwrap();
        let text = String::from_utf8(buf).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(!text.contains("secret_abc"));
        assert!(!text.contains("hunter2"));
        assert!(!text.contains("tok123"));
        assert!(!text.contains("tok_xyz"));

        let first: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first["schemaVersion"], 1);
        assert_eq!(first["event"], "job.started");
        assert_eq!(first["jobId"], "job-1");
        assert_eq!(first["details"]["authorization"], "REDACTED");
        assert_eq!(first["details"]["nested"]["password"], "REDACTED");
        assert!(
            first["details"]["nested"]["url"]
                .as_str()
                .unwrap()
                .contains("token=REDACTED")
        );
    }

    #[test]
    fn scrub_text_handles_multibyte_prefixes_without_panicking() {
        // Byte 7 falls inside a UTF-8 code point for these prefixes; the
        // bearer-prefix probe must not slice at a non-boundary.
        for input in ["日本語", "ééééabc", "ééé Bearer tok_secret"] {
            let out = scrub_text(input);
            assert!(!out.contains("tok_secret"));
        }
        assert_eq!(scrub_text("日本語"), "日本語");
        assert_eq!(scrub_text("ééééabc"), "ééééabc");
    }

    #[test]
    fn ordinary_diagnostic_credentials_and_object_keys_do_not_reach_ndjson() {
        for message in [
            "Authorization: Basic SYNTHETIC_MARKER",
            "Set-Cookie: name=SYNTHETIC_MARKER; Path=/",
            "Impartus_PASSWORD = 'SYNTHETIC_MARKER with spaces'",
            "X-API-KEY: SYNTHETIC_MARKER",
            "Bearer\t\tSYNTHETIC_MARKER",
            r#"{"accessToken":"SYNTHETIC_MARKER"}"#,
        ] {
            let mut event = Event::failure("job-1", "check", message, Utc::now());
            event.details = Some(json!({
                "nested": [{"password=SYNTHETIC_MARKER": "SYNTHETIC_MARKER"}],
                "authorization": {"SYNTHETIC_MARKER": 1234},
                "refresh_token": 987654,
                "count": 7
            }));
            let writer = EventWriter::new(Vec::new());
            writer.emit(event).unwrap();
            let output = String::from_utf8(writer.into_inner().unwrap()).unwrap();
            assert!(!output.contains("SYNTHETIC_MARKER"));
            let value: Value = serde_json::from_str(&output).unwrap();
            assert_eq!(value["details"]["refresh_token"], "REDACTED");
            assert_eq!(value["details"]["count"], 7);
            assert_eq!(value["error"], "REDACTED");
        }
    }

    #[test]
    fn prose_that_mentions_credential_words_is_kept() {
        for message in [
            "username and password are required",
            "Public Key Cryptography",
            "Basic Algorithms",
            "Digital Signature schemes",
            "invalid playlist key format",
            "lecture-07-key-exchange.mp4",
        ] {
            assert_eq!(scrub_text(message), message);
        }
    }

    #[test]
    fn labelled_credentials_are_dropped_whole() {
        for message in [
            "token=abc",
            "invalid token: abc",
            "password : 'hunter2'",
            "Authorization Basic dXNlcjpwYXNz",
            "basic Zm9vOmJhcg==",
            "failed with Bearer abc.def",
        ] {
            assert_eq!(scrub_text(message), "REDACTED", "{message}");
        }
    }

    #[test]
    fn quoted_scheme_values_are_dropped() {
        for message in [
            r#"Bearer "fake-one""#,
            "x Bearer 'fake one'",
            "request failed: Bearer\n'fake'",
            r#"Authorization Basic "Zm9vOmJhcg==""#,
        ] {
            assert_eq!(scrub_text(message), "REDACTED", "{message}");
        }
        assert_eq!(
            scrub_text(r#"the "Bearer" scheme"#),
            r#"the "Bearer" scheme"#
        );
    }

    #[test]
    fn percent_encoded_assignments_are_dropped() {
        for message in [
            "password%3Dfake-abc",
            "token%3afake",
            "user%3Dx%26password%3Dfake",
            "password%253Dfake",
            "%7B%22password%22%3A%22fake%22%7D",
        ] {
            assert_eq!(scrub_text(message), "REDACTED", "{message}");
        }
        for message in [
            "100% of password checks failed",
            "password%20reset%20failed",
        ] {
            assert_eq!(scrub_text(message), message);
        }
    }

    #[test]
    fn oversized_diagnostics_are_dropped() {
        assert_eq!(
            scrub_text(&"a".repeat(MAX_SCRUB_INPUT_BYTES + 1)),
            "REDACTED"
        );
        assert_eq!(scrub_text(&"a".repeat(64)), "a".repeat(64));
    }

    #[test]
    fn lecture_event_requires_artifact_id() {
        let ev = Event::new(EventType::LectureStarted, "job-2", "download");
        assert!(ev.validate().is_err());
    }
}
