//! What the arguments of a Grok process tell: how it runs, and the surface of
//! its sessions.

use crate::model::ProcessInfo;
use crate::providers::option;
use std::path::Path;

/// How a Grok process runs, by its arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// No subcommand: the TUI, or a headless prompt with `-p`.
    Cli,
    /// `agent stdio`, the Agent Client Protocol server.
    Acp,
    /// A word that may be a subcommand or a prompt.
    Unclear,
    /// The arguments could not be read whole.
    Unknown,
}

/// The options that take a value, the CLI's and those of `agent` (Grok CLI
/// 1.0.116, 2026-12-24).
const VALUE_OPTIONS: &[&str] = &[
    "add-dir",
    "agent",
    "agent-profile",
    "agents",
    "allow",
    "allowed-tools",
    "allowedTools",
    "api-key",
    "append-system-prompt",
    "auth-token",
    "background-shell-timeout",
    "background-wait-timeout",
    "cli-chat-proxy-base-url",
    "client-identifier",
    "compaction-detail",
    "compaction-mode",
    "conversation-history-file",
    "cwd",
    "debug-file",
    "deny",
    "disallowed-tools",
    "disallowedTools",
    "effort",
    "exclude-tools",
    "grok-ws-origin",
    "grok-ws-url",
    "harness",
    "header",
    "hunk-tracker-mode",
    "image",
    "installer",
    "json-schema",
    "leader-socket",
    "load",
    "m",
    "max-turns",
    "min-version",
    "mode",
    "model",
    "output-format",
    "permission-mode",
    "plugin-dir",
    "prompt-file",
    "prompt-json",
    "reasoning-effort",
    "ref",
    "rules",
    "s",
    "sandbox",
    "session-id",
    "statsig-overrides",
    "storage-mode",
    "system-prompt",
    "system-prompt-file",
    "system-prompt-override",
    "tools",
    "workspace",
    "worktree-base",
    "worktree-ref",
    "xai-api-base-url",
];
/// Its options whose value is optional: they take the next argument unless
/// that begins with `-`.
const OPTIONAL_VALUE: &[&str] = &["fork", "r", "resume", "w", "worktree"];

pub fn mode(args: &[String]) -> Mode {
    if !crate::platform::arguments_known(args) {
        return Mode::Unknown;
    }
    let mut words = Vec::new();
    // Whether the last argument was an option in neither list, which may take
    // a value all the same, and whether a prompt may have begun in one's place.
    let (mut unlisted, mut prompt) = (false, false);
    let mut args = args[1..].iter().peekable();
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        let may_be_value = std::mem::take(&mut unlisted);
        match option(arg) {
            // A headless prompt: the words around `-p` are joined to it.
            Some(("p" | "print" | "single", None)) => return Mode::Cli,
            Some((name, None)) if VALUE_OPTIONS.contains(&name) => {
                if args.next().is_none() {
                    return Mode::Unclear;
                }
            }
            Some((name, None)) if OPTIONAL_VALUE.contains(&name) => {
                args.next_if(|next| !next.starts_with('-'));
            }
            Some((_, value)) => unlisted = value.is_none(),
            // The first words of a prompt.
            None if words.is_empty() && !crate::platform::may_be_command(arg) => {
                if !may_be_value {
                    return Mode::Cli;
                }
                prompt = true;
            }
            None => words.push(arg.as_str()),
        }
        if words.len() == 2 {
            break;
        }
    }
    match words[..] {
        [] => Mode::Cli,
        ["agent", "stdio"] if !prompt => Mode::Acp,
        _ => Mode::Unclear,
    }
}

/// Whether an executable is the Grok CLI's: `grok` by its name, and the
/// `agent` the CLI installs beside it only in its own `.grok/bin`, as the
/// Cursor CLI installs an `agent` too. Both separators count, so a Windows
/// path reads the same on every host.
pub fn is_executable(path: &Path) -> bool {
    let path = path.to_string_lossy().to_ascii_lowercase();
    let mut parts = path.rsplit(['/', '\\']);
    match parts.next() {
        Some("grok" | "grok.exe") => true,
        Some("agent" | "agent.exe") => parts.next() == Some("bin") && parts.next() == Some(".grok"),
        _ => false,
    }
}

/// A process label as the helpers list and kill show it.
pub fn label(process: &ProcessInfo) -> &'static str {
    match mode(&process.args) {
        Mode::Cli => "Grok CLI",
        Mode::Acp => "Grok ACP server",
        Mode::Unclear => "Grok CLI or command",
        Mode::Unknown => "Grok process",
    }
}

/// Where a session runs, and the evidence that named it, or why it is not
/// known.
pub(super) fn surface(process: &ProcessInfo) -> Result<(String, String), &'static str> {
    match mode(&process.args) {
        Mode::Cli => Ok(("cli".into(), "grok process without a subcommand".into())),
        Mode::Acp => Ok(
            match process
                .launcher
                .as_deref()
                .and_then(crate::providers::antigravity::host_name)
            {
                Some((surface, name)) => (surface, format!("grok agent stdio started by {name:?}")),
                None => (
                    "acp".into(),
                    "grok agent stdio; the program that started it is not known".into(),
                ),
            },
        ),
        Mode::Unclear => Err(
            "Its process's first word may be a subcommand or a prompt, so its surface is not known.",
        ),
        Mode::Unknown => {
            Err("Its process's arguments could not be read, so its surface is not known.")
        }
    }
}
