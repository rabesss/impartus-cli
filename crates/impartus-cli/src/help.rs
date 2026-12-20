//! Static, terminal-width-independent help payloads matching `internal/cli/cli_help.go`.

use serde::Serialize;

use crate::json_envelope::flag_takes_value;

#[derive(Debug, Clone, Serialize)]
pub struct CommandSummary {
    pub name: &'static str,
    pub usage: &'static str,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityPayload {
    pub name: &'static str,
    pub description: &'static str,
    pub default_mode: &'static str,
    pub flags: &'static [&'static str],
    pub commands: &'static [CommandSummary],
}

#[derive(Debug, Clone, Serialize)]
pub struct CommandHelpPayload {
    pub command: &'static str,
    pub description: &'static str,
    pub usage: &'static [&'static str],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flags: Option<&'static [&'static str]>,
}

const ROOT_FLAGS: &[&str] = &["--json", "-h, --help"];

const ROOT_COMMANDS: &[CommandSummary] = &[
    CommandSummary {
        name: "version",
        usage: "impartus version [--json]",
    },
    CommandSummary {
        name: "courses",
        usage: "impartus courses [--json]",
    },
    CommandSummary {
        name: "lectures",
        usage: "impartus lectures -s <subject> -S <session> [--json]",
    },
    CommandSummary {
        name: "doctor",
        usage: "impartus doctor [flags] [--json]",
    },
    CommandSummary {
        name: "library",
        usage: "impartus library <list|show|verify> [flags] [--json]",
    },
    CommandSummary {
        name: "serve",
        usage: "impartus serve [--port <1-65535>] [--library-path <path>] [--json]",
    },
];

pub fn root_capability() -> CapabilityPayload {
    CapabilityPayload {
        name: "impartus",
        description: "List Impartus courses and lectures, inspect the local library, or run the optional loopback API server.",
        default_mode: "cli",
        flags: ROOT_FLAGS,
        commands: ROOT_COMMANDS,
    }
}

pub fn command_help(name: &str) -> Option<CommandHelpPayload> {
    match name {
        "version" => Some(CommandHelpPayload {
            command: "version",
            description: "Print CLI version and build metadata.",
            usage: &["impartus version [--json]"],
            flags: None,
        }),
        "courses" => Some(CommandHelpPayload {
            command: "courses",
            description: "List enrolled Impartus courses for the authenticated account.",
            usage: &["impartus courses [--json]"],
            flags: None,
        }),
        "lectures" => Some(CommandHelpPayload {
            command: "lectures",
            description: "List lectures for a subject and session.",
            usage: &["impartus lectures -s <subject> -S <session> [--json]"],
            flags: None,
        }),
        "doctor" => Some(CommandHelpPayload {
            command: "doctor",
            description: "Verify mpv, ffmpeg, config/token permissions, state dir, IPC runtime, and SQLite WAL library.",
            usage: &["impartus doctor [flags] [--json]"],
            flags: Some(&[
                "--config-path <path>",
                "--token-path <path>",
                "--state-dir <dir>",
                "--library-path <path>",
                "--legacy-mpv-mode",
            ]),
        }),
        "library" => Some(CommandHelpPayload {
            command: "library",
            description: "Inspect and verify locally materialized lecture artifacts in SQLite.",
            usage: &[
                "impartus library list [--json]",
                "impartus library show <artifact-id> [--json]",
                "impartus library verify [--hash] [--container] [--latest] [artifact-id] [--json]",
            ],
            flags: None,
        }),
        "library.list" => Some(CommandHelpPayload {
            command: "library.list",
            description: "List local artifact IDs or, in JSON mode, full records and file history.",
            usage: &["impartus library list [--library-path <path>] [--json]"],
            flags: None,
        }),
        "library.show" => Some(CommandHelpPayload {
            command: "library.show",
            description: "Show an artifact or, in JSON mode, its manifest and file history.",
            usage: &["impartus library show <artifact-id> [--library-path <path>] [--json]"],
            flags: None,
        }),
        "library.verify" => Some(CommandHelpPayload {
            command: "library.verify",
            description: "Verify materialized files on disk (with optional --hash backfill/recheck and --container signature check).",
            usage: &[
                "impartus library verify [--hash] [--container] [--latest] [artifact-id] [--library-path <path>] [--json]",
            ],
            flags: None,
        }),
        "serve" => Some(CommandHelpPayload {
            command: "serve",
            description: "Run the optional loopback REST API server (requires --features server for live serving).",
            usage: &["impartus serve [--port <1-65535>] [--library-path <path>] [--json]"],
            flags: None,
        }),
        _ => None,
    }
}

pub enum HelpResolution {
    None,
    Root,
    Command(CommandHelpPayload),
    Error(String),
}

fn is_help_flag(s: &str) -> bool {
    matches!(s, "--help" | "-h" | "-help")
}

/// Resolves explicit `help ...` and trailing `--help`/`-h` before command dispatch.
pub fn resolve_help(args: &[String]) -> HelpResolution {
    if args.is_empty() {
        return HelpResolution::None;
    }

    // Explicit `help`, `--help`, `-help`, `-h` leading forms
    if args[0] == "help" || is_help_flag(&args[0]) {
        let rest = &args[1..];
        let mut filtered: Vec<&str> = Vec::new();
        for tok in rest {
            if is_help_flag(tok) {
                if !filtered.is_empty() && args[0] != "help" {
                    return HelpResolution::Error(format!("unexpected extra help flag: {tok}"));
                }
                continue;
            }
            filtered.push(tok.as_str());
        }
        return match filtered.as_slice() {
            [] => HelpResolution::Root,
            [cmd] => match command_help(cmd) {
                Some(p) => HelpResolution::Command(p),
                None => HelpResolution::Error(format!("unknown help topic: {cmd}")),
            },
            ["library", sub] => {
                let dotted = format!("library.{sub}");
                match command_help(&dotted) {
                    Some(p) => HelpResolution::Command(p),
                    None => HelpResolution::Error(format!("unknown library subcommand: {sub}")),
                }
            }
            _ => HelpResolution::Error(format!("invalid help arguments: {}", filtered.join(" "))),
        };
    }

    // Trailing `--help` / `-h` before `--` (ignoring values of value-taking flags)
    let mut has_help = false;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--" {
            break;
        }
        if is_help_flag(tok) {
            has_help = true;
            break;
        }
        if flag_takes_value(&args[..i], tok) && i + 1 < args.len() {
            i += 2;
            continue;
        }
        i += 1;
    }

    if !has_help {
        return HelpResolution::None;
    }

    if args[0] == "library" {
        if let Some(sub) = args.get(1).filter(|s| !s.starts_with('-')) {
            let dotted = format!("library.{sub}");
            return match command_help(&dotted) {
                Some(p) => HelpResolution::Command(p),
                None => HelpResolution::Error(format!("unknown library subcommand: {sub}")),
            };
        }
    }

    match command_help(&args[0]) {
        Some(p) => HelpResolution::Command(p),
        None => HelpResolution::Error(format!("unknown command: {}", args[0])),
    }
}

pub fn render_root_human() -> String {
    let cap = root_capability();
    let mut out = format!(
        "{} — {}\n\nUsage:\n  impartus <command> [flags]\n\nCommands:\n",
        cap.name, cap.description
    );
    for c in cap.commands {
        out.push_str(&format!("  {:<10} {}\n", c.name, c.usage));
    }
    out.push_str("\nGlobal Flags:\n");
    for f in cap.flags {
        out.push_str(&format!("  {f}\n"));
    }
    out
}

pub fn render_command_human(p: &CommandHelpPayload) -> String {
    let mut out = format!("{} — {}\n\nUsage:\n", p.command, p.description);
    for u in p.usage {
        out.push_str(&format!("  {u}\n"));
    }
    if let Some(flags) = p.flags {
        out.push_str("\nFlags:\n");
        for f in flags {
            out.push_str(&format!("  {f}\n"));
        }
    }
    out
}
