//! What the arguments and the environment of a Cursor process tell: how it
//! runs, and where it keeps its chats.

use crate::model::ProcessInfo;
use crate::providers::option;
use std::ffi::{OsStr, OsString};
use std::path::Path;

/// How a process of the Cursor CLI runs, by its arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The CLI with a chat: without a subcommand, interactive or in print
    /// mode, or with `agent`, `ls` or `resume`.
    Cli,
    /// `worker-server`, which the CLI starts beside itself and which holds
    /// no chat.
    Worker,
    /// `acp`, the Agent Client Protocol server, whose sessions are kept
    /// apart from the CLI's chats.
    Acp,
    /// A word that is a subcommand, such as `status`, or a one-word prompt,
    /// which only the CLI's own list of subcommands tells apart, or
    /// arguments not understood: the CLI with a chat or a command.
    Unclear,
    /// The arguments could not be read whole, so any of these.
    Unknown,
}

impl Mode {
    /// Whether a process in this mode may run a chat of the CLI.
    pub fn may_chat(self) -> bool {
        matches!(self, Mode::Cli | Mode::Unclear | Mode::Unknown)
    }
}

/// The CLI's options that take a value (read in its bundle, 2026.11.22).
const VALUE_OPTIONS: &[&str] = &[
    "add-dir",
    "agent-endpoint",
    "allowed-tools",
    "api-key",
    "background-shell-timeout",
    "base-url",
    "computer-use-coords",
    "conversation-group-id",
    "conversation-history-file",
    "exclude-tools",
    "format",
    "H",
    "harness",
    "header",
    "http-version",
    "local-agent-api-key",
    "min-version",
    "mode",
    "model",
    "output-format",
    "plugin-dir",
    "repo-endpoint",
    "repo-http-version",
    "sandbox",
    "statsig-overrides",
    "system-prompt",
    "workspace",
    "worktree-base",
];
/// Its options whose value is optional: they take the next argument unless
/// it is an option.
const OPTIONAL_VALUE: &[&str] = &["resume", "w", "worktree"];

/// Whether a script runtime's script, lowercase with `/`, is the CLI's:
/// `cursor-agent/versions/<version>/index.js`, the version as the CLI's
/// launcher accepts it (`2026.11.22-e9042b2`, or with a build time
/// `2026.11.22-08-40-04-e9042b2`).
pub fn is_cli_script(script: &str) -> bool {
    let Some(rest) = script.strip_suffix("/index.js") else {
        return false;
    };
    let Some((parent, version)) = rest.rsplit_once('/') else {
        return false;
    };
    let digits = |part: &str, min: usize, max: usize| {
        (min..=max).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit())
    };
    let Some((date, rest)) = version.split_once('-') else {
        return false;
    };
    let date: Vec<&str> = date.split('.').collect();
    let mut rest: Vec<&str> = rest.split('-').collect();
    let commit = rest.pop().unwrap_or_default();
    parent.ends_with("/cursor-agent/versions")
        && matches!(date[..], [y, m, d] if digits(y, 4, 4) && digits(m, 1, 2) && digits(d, 1, 2))
        && (rest.is_empty()
            || matches!(rest[..], [h, m, s] if [h, m, s].iter().all(|p| digits(p, 2, 2))))
        && !commit.is_empty()
        && commit
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn mode(args: &[String]) -> Mode {
    if !crate::platform::arguments_known(args) {
        return Mode::Unknown;
    }
    let Some(script) = crate::platform::runtime_script(args) else {
        return Mode::Unknown;
    };
    let start = args
        .iter()
        .position(|arg| arg == script)
        .map_or(0, |n| n + 1);
    let mut args = args[start..].iter().peekable();
    while let Some(arg) = args.next() {
        // Only prompt words follow.
        if arg == "--" {
            return Mode::Cli;
        }
        match option(arg) {
            Some((_, Some(_))) => {}
            Some((name, None)) if VALUE_OPTIONS.contains(&name) => {
                if args.next().is_none() {
                    return Mode::Unclear;
                }
            }
            Some((name, None)) if OPTIONAL_VALUE.contains(&name) => {
                args.next_if(|next| option(next).is_none());
            }
            Some(_) => {}
            None => {
                return match arg.as_str() {
                    "agent" | "ls" | "resume" => Mode::Cli,
                    "worker-server" => Mode::Worker,
                    "acp" => Mode::Acp,
                    word if word.starts_with(|c: char| c.is_ascii_lowercase())
                        && word
                            .chars()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') =>
                    {
                        Mode::Unclear
                    }
                    // The first words of a prompt.
                    _ => Mode::Cli,
                };
            }
        }
    }
    Mode::Cli
}

/// A process label as the helpers list and kill show it.
pub fn label(process: &ProcessInfo) -> &'static str {
    match mode(&process.args) {
        Mode::Cli => "Cursor CLI",
        Mode::Worker => "Cursor worker server",
        Mode::Acp => "Cursor ACP server",
        Mode::Unclear => "Cursor CLI or command",
        Mode::Unknown => "Cursor process",
    }
}

/// The directory a CLI keeps its chats in, before it is resolved, from its
/// `CURSOR_CONFIG_DIR` and `XDG_CONFIG_HOME`: `None` for the default,
/// `~/.cursor`. An empty value is not set.
pub fn config_dir(config: Option<&OsStr>, xdg: Option<&OsStr>) -> Option<OsString> {
    fn set(value: Option<&OsStr>) -> Option<&OsStr> {
        value.filter(|value| !value.is_empty())
    }
    set(config)
        .map(OsStr::to_os_string)
        .or_else(|| set(xdg).map(|xdg| Path::new(xdg).join("cursor").into_os_string()))
}
