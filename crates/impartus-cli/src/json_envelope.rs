//! Deterministic `--json` envelope schemas and global `--json` flag stripping
//! matching `internal/cli/cli_json.go`.

use impartus_core::events::scrub_text;
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Clone, Serialize)]
pub struct JsonError {
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct JsonMeta {
    pub command: String,
    pub mode: &'static str,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct JsonEnvelope<T: Serialize> {
    pub success: bool,
    pub data: T,
    pub error: Option<JsonError>,
    pub meta: JsonMeta,
}

impl<T: Serialize> JsonEnvelope<T> {
    pub fn success(command: impl Into<String>, data: T) -> Self {
        Self {
            success: true,
            data,
            error: None,
            meta: JsonMeta {
                command: command.into(),
                mode: "json",
                warnings: Vec::new(),
            },
        }
    }

    pub fn success_with_warnings(
        command: impl Into<String>,
        data: T,
        warnings: Vec<String>,
    ) -> Self {
        Self {
            success: true,
            data,
            error: None,
            meta: JsonMeta {
                command: command.into(),
                mode: "json",
                warnings,
            },
        }
    }

    pub fn error_with_data(command: impl Into<String>, data: T, message: &str) -> Self {
        Self {
            success: false,
            data,
            error: Some(JsonError {
                message: scrub_text(message),
            }),
            meta: JsonMeta {
                command: command.into(),
                mode: "json",
                warnings: Vec::new(),
            },
        }
    }
}

impl JsonEnvelope<Value> {
    pub fn error(command: impl Into<String>, message: &str) -> Self {
        Self::error_with_data(command, Value::Null, message)
    }
}

/// Returns `true` if `flag` consumes the next argument token (matching `cli_json.go`).
pub fn flag_takes_value(flag: &str) -> bool {
    matches!(
        flag,
        "-s" | "--subject"
            | "-S"
            | "--session"
            | "--ttid"
            | "--start"
            | "--end"
            | "--quality"
            | "--views"
            | "--format"
            | "-o"
            | "--output"
            | "-l"
            | "--lecture"
            | "--mpv-mode"
            | "--interval"
            | "--port"
            | "--library-path"
            | "--config-path"
            | "--token-path"
            | "--state-dir"
    )
}

/// Extracts `--json` anywhere before `--` while preserving value arguments for
/// flags that consume a following token.
pub fn strip_global_json_flag(args: &[String]) -> (Vec<String>, bool) {
    let mut out = Vec::with_capacity(args.len());
    let mut json_mode = false;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            out.extend_from_slice(&args[i..]);
            break;
        }
        if arg == "--json" {
            json_mode = true;
            i += 1;
            continue;
        }
        out.push(arg.clone());
        if flag_takes_value(arg) && i + 1 < args.len() {
            out.push(args[i + 1].clone());
            i += 2;
            continue;
        }
        i += 1;
    }
    (out, json_mode)
}
