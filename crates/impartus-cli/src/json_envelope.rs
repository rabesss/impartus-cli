//! Deterministic `--json` envelope schemas and global `--json` flag stripping.

use clap::CommandFactory;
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

/// Only options recognized by the selected command can consume a following
/// token. Query clap's own definitions, including nested library commands.
pub(crate) fn flag_takes_value(root: &clap::Command, prefix: &[String], flag: &str) -> bool {
    let Some(name) = flag.strip_prefix('-') else {
        return false;
    };
    let mut command = root;
    for token in prefix {
        let Some(next) = command.find_subcommand(token) else {
            break;
        };
        command = next;
    }
    command.get_arguments().any(|arg| {
        arg.get_action().takes_values()
            && !arg.is_require_equals_set()
            && match name.strip_prefix('-') {
                Some(long) => arg.get_long() == Some(long),
                None => name.len() == 1 && arg.get_short() == name.chars().next(),
            }
    })
}

/// Extracts `--json` anywhere before `--` while preserving value arguments for
/// flags that consume a following token.
pub fn strip_global_json_flag(args: &[String]) -> (Vec<String>, bool) {
    let root = crate::Cli::command();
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
        let consumes_next = flag_takes_value(&root, &out, arg);
        out.push(arg.clone());
        if consumes_next && i + 1 < args.len() {
            out.push(args[i + 1].clone());
            i += 2;
            continue;
        }
        i += 1;
    }
    (out, json_mode)
}
