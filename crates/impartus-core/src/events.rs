//! Version-1 NDJSON event stream and boundary credential scrubbing
//! matching `internal/events/events.go` and `internal/events/scrub.go`.

use chrono::{DateTime, Utc};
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

/// Scrubs URL credentials and bearer tokens embedded in free-form strings.
pub fn scrub_text(input: &str) -> String {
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
        if rest
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bearer "))
        {
            out.push_str("Bearer REDACTED");
            let after_prefix = &rest[7..];
            let token_len = after_prefix
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | ',' | ';')
                })
                .unwrap_or(after_prefix.len());
            let target = idx + 7 + token_len;
            while let Some(&(next_idx, _)) = chars.peek() {
                if next_idx < target {
                    chars.next();
                } else {
                    break;
                }
            }
            continue;
        }
        out.push(ch);
        chars.next();
    }
    out
}

/// Recursively scrubs sensitive JSON object members and embedded URL/bearer secrets.
pub fn scrub_json_value(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if is_sensitive_key(k) {
                    redact_all_strings(v);
                } else {
                    scrub_json_value(v);
                }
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

fn redact_all_strings(value: &mut Value) {
    match value {
        Value::String(s) => *s = "REDACTED".to_string(),
        Value::Array(items) => {
            for item in items.iter_mut() {
                redact_all_strings(item);
            }
        }
        Value::Object(map) => {
            for (_, v) in map.iter_mut() {
                redact_all_strings(v);
            }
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
    fn multilingual_topic_survives_ndjson_and_leaves_writer_usable() {
        let writer = EventWriter::new(Vec::new());
        // The seventh byte falls inside the first multibyte character.
        let topic = "Class 数学: परिचय 📝";
        let mut started = Event::new(EventType::JobStarted, "job-1", "test");
        started.lecture = Some(EventLecture {
            ttid: 1,
            seq_no: 1,
            topic: topic.into(),
        });
        writer.emit(started).unwrap();
        writer
            .emit(Event::new(EventType::JobCompleted, "job-1", "test"))
            .unwrap();
        assert!(writer.terminal_emitted());

        let text = String::from_utf8(writer.into_inner().unwrap()).unwrap();
        let lines: Vec<Event> = text
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].lecture.as_ref().unwrap().topic, topic);
        assert_eq!(lines[1].event_type, EventType::JobCompleted);
    }

    #[test]
    fn lecture_event_requires_artifact_id() {
        let ev = Event::new(EventType::LectureStarted, "job-2", "download");
        assert!(ev.validate().is_err());
    }
}
