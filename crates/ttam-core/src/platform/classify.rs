//! What a process is, by its name, executable and arguments.
//!
//! This classifies candidates only: what a provider's process is called does not
//! show that it runs a session.

use super::arguments_known;
use crate::model::{OwnerProcess, ProcessInfo, ProcessRole, Provider};
use std::path::Path;

/// Cheap discovery filter only. A matching name permits inspecting the native
/// executable and command line; it cannot establish a provider or a live row.
pub(super) fn plausible_provider_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "codex"
            | "codex.exe"
            | "claude"
            | "claude.exe"
            | "agy"
            | "agy.exe"
            | "grok"
            | "grok.exe"
            | "agent"
            | "agent.exe"
            | "node"
            | "node.exe"
            | "nodejs"
            | "nodejs.exe"
            | "bun"
            | "bun.exe"
            | "codex-app-server"
            | "codex-app-server.exe"
            | "codex-exec-server"
            | "codex-exec-server.exe"
            | "code-mode-host"
            | "code-mode-host.exe"
            // Linux comm is limited to 15 bytes, even when /proc/exe has the
            // complete infrastructure executable name.
            | "codex-app-serve"
            | "codex-exec-serv"
    ) || numeric_version(name.strip_suffix(".exe").unwrap_or(&name))
        || renamed_claude_image(&name)
}

/// Whether a process name is T3 Code's: `T3 Code (Beta).exe` on Windows
/// (observed), also without the channel in parentheses, without `.exe` or
/// written `t3code` or `t3-code`. Its processes are read, never classified
/// as a provider's: the one that runs a thread's provider process hosts the
/// thread while it waits for its delegates.
pub(super) fn t3_code_name(name: &str) -> bool {
    let name = name.trim().to_ascii_lowercase();
    let stem = name.strip_suffix(".exe").unwrap_or(&name);
    let stem = match stem.trim_end().strip_suffix(')') {
        Some(rest) => rest.rsplit_once('(').map_or(stem, |(head, _)| head),
        None => stem,
    };
    stem.chars()
        .filter(|c| !matches!(c, ' ' | '-' | '_'))
        .eq("t3code".chars())
}

/// Whether `process` is one of T3 Code's, by its executable's name.
pub fn is_t3_code(process: &ProcessInfo) -> bool {
    t3_code_name(&file_name(&process.executable))
}

/// Claude Code's Windows self-update renames the running `claude.exe` to
/// `claude.exe.old.<unix-ms>.<pid>`. The kernel image name that the process list gives
/// follows the rename, while the loader path still ends in `claude.exe`
/// (observed 2026-11-13, Claude Code 2.1.322). The process is still a live CLI.
fn renamed_claude_image(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("claude.exe.old.") else {
        return false;
    };
    let mut parts = rest.split('.');
    let valid = |part: Option<&str>| {
        part.is_some_and(|p| {
            !p.is_empty() && p.len() <= 20 && p.bytes().all(|b| b.is_ascii_digit())
        })
    };
    valid(parts.next()) && valid(parts.next()) && parts.next().is_none()
}

fn numeric_version(version: &str) -> bool {
    version.len() <= 64
        && version.split('.').count() >= 3
        && version
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Candidate classification, including provider infrastructure. This is never
/// sufficient evidence to create a live agent/session row.
pub fn provider_for_process(process: &ProcessInfo) -> Option<Provider> {
    let mut executable = file_name(&process.executable);
    if renamed_claude_image(&executable) {
        executable = "claude.exe".into();
    }
    if is_native_claude_version(&process.executable) && !is_claude_desktop(process) {
        return Some(Provider::Claude);
    }
    match executable.as_str() {
        "codex"
        | "codex.exe"
        | "codex-app-server"
        | "codex-app-server.exe"
        | "codex-exec-server"
        | "codex-exec-server.exe"
        | "code-mode-host"
        | "code-mode-host.exe" => Some(Provider::Codex),
        "claude" | "claude.exe" if !is_claude_desktop(process) => Some(Provider::Claude),
        "agy" | "agy.exe" => Some(Provider::Antigravity),
        _ if crate::providers::grok::is_executable(&process.executable) => Some(Provider::Grok),
        "node" | "node.exe" | "nodejs" | "nodejs.exe" | "bun" | "bun.exe" => {
            // An arbitrary later argument mentioning a provider is not a script
            // identity. Only the runtime's first non-option script is inspected.
            let script = runtime_script(&process.args)?;
            let script = script.replace('\\', "/").to_ascii_lowercase();
            if script.ends_with("/@openai/codex/bin/codex.js") {
                Some(Provider::Codex)
            } else if script.ends_with("/@anthropic-ai/claude-code/cli.js") {
                Some(Provider::Claude)
            } else if crate::providers::cursor::is_cli_script(&script) {
                Some(Provider::Cursor)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Whether [`provider_for_process`] tells `process`'s provider, or that it
/// has none, from what the scan read. Not when its executable could not be
/// read, nor for a script runtime whose arguments do not name its script: a
/// failed read gives no arguments, and a list cut at [`MAX_ARGUMENTS`](super::MAX_ARGUMENTS)
/// may end before it.
pub fn classified(process: &ProcessInfo) -> bool {
    if process.executable.as_os_str().is_empty() {
        return false;
    }
    !runtime(&process.executable)
        || arguments_known(&process.args)
        || runtime_script(&process.args).is_some()
}

fn is_native_claude_version(executable: &Path) -> bool {
    let normalized = executable.to_string_lossy().replace('\\', "/");
    let Some((parent, version)) = normalized.rsplit_once('/') else {
        return false;
    };
    parent.ends_with("/.local/share/claude/versions") && numeric_version(version)
}

/// A short public-safe label. Never formats command lines or arbitrary arguments.
pub fn process_label(process: &ProcessInfo) -> String {
    match provider_for_process(process) {
        None => "Other process",
        Some(Provider::Codex) => codex_mode(process).label(),
        Some(Provider::Antigravity) => crate::providers::antigravity::label(process),
        Some(Provider::Cursor) => crate::providers::cursor::label(process),
        Some(Provider::Grok) => crate::providers::grok::label(process),
        Some(Provider::Claude) => "Claude CLI",
    }
    .into()
}

/// Whether the executable is a script runtime, whose provider its first
/// script names.
fn runtime(executable: &Path) -> bool {
    matches!(
        file_name(executable).as_str(),
        "node" | "node.exe" | "nodejs" | "nodejs.exe" | "bun" | "bun.exe"
    )
}

/// Whether `process`'s CLI is told from a server by its arguments, which
/// TTAM then reads itself.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn mode_from_arguments(process: &ProcessInfo) -> bool {
    match provider_for_process(process) {
        Some(Provider::Antigravity | Provider::Codex) => !runtime(&process.executable),
        Some(Provider::Cursor | Provider::Grok) => true,
        _ => false,
    }
}

/// What kill knows of a process that owns rows. A Codex process counts as
/// its CLI only without a subcommand or with `exec`, `e`, `resume` or
/// `fork` (`codex_mode`). Any other subcommand, for example
/// `mcp-server`, may host threads for another client, so kill refuses it.
/// This can also refuse a one-word lowercase prompt or option value
/// that reads like a server command. An `agy` process counts
/// as its CLI only without any subcommand: `agy acp` and its workers serve
/// a client's sessions. Without its whole argument list neither can be told
/// from a server.
pub fn owner_process(process: &ProcessInfo) -> OwnerProcess {
    let role = match provider_for_process(process) {
        None => ProcessRole::Host,
        Some(Provider::Claude) => ProcessRole::Cli(Provider::Claude),
        Some(Provider::Codex) => {
            let mode = codex_mode(process);
            return match mode {
                CodexMode::Cli => OwnerProcess::cli(Provider::Codex),
                CodexMode::Unknown => OwnerProcess {
                    label: mode.label().into(),
                    role: ProcessRole::Unknown,
                },
                CodexMode::Other => OwnerProcess::host("Codex process in a server or tool mode"),
                CodexMode::AppServer | CodexMode::Helper(_) => OwnerProcess::host(mode.label()),
            };
        }
        Some(Provider::Antigravity) => match crate::providers::antigravity::mode(&process.args) {
            crate::providers::antigravity::Mode::Cli => ProcessRole::Cli(Provider::Antigravity),
            crate::providers::antigravity::Mode::Unknown => ProcessRole::Unknown,
            _ => ProcessRole::Host,
        },
        Some(Provider::Cursor) => match crate::providers::cursor::mode(&process.args) {
            crate::providers::cursor::Mode::Cli => ProcessRole::Cli(Provider::Cursor),
            crate::providers::cursor::Mode::Unclear | crate::providers::cursor::Mode::Unknown => {
                ProcessRole::Unknown
            }
            _ => ProcessRole::Host,
        },
        Some(Provider::Grok) => match crate::providers::grok::mode(&process.args) {
            crate::providers::grok::Mode::Cli => ProcessRole::Cli(Provider::Grok),
            crate::providers::grok::Mode::Acp => ProcessRole::Host,
            _ => ProcessRole::Unknown,
        },
    };
    OwnerProcess {
        label: process_label(process),
        role,
    }
}

#[derive(Clone, Copy)]
pub(crate) enum CodexMode {
    Cli,
    AppServer,
    /// A word that could name another server or tool.
    Other,
    /// Infrastructure that owns no sessions.
    Helper(&'static str),
    Unknown,
}

impl CodexMode {
    fn command(word: &str) -> Self {
        match word {
            "app-server" => Self::AppServer,
            "exec-server" => Self::Helper("Codex exec server"),
            "code-mode-host" => Self::Helper("Codex code mode host"),
            "daemon" => Self::Helper("Codex daemon supervisor"),
            _ => Self::Other,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Cli => "Codex CLI",
            Self::AppServer => "Codex app server",
            Self::Helper(label) => label,
            Self::Unknown | Self::Other => "Codex process",
        }
    }
}

/// Root options only. An option specific to a subcommand cannot safely
/// consume a word while we are still looking for that subcommand.
fn codex_takes_value(option: &str) -> bool {
    matches!(
        option,
        "-c" | "--config"
            | "-C"
            | "--cd"
            | "--add-dir"
            | "-p"
            | "--profile"
            | "-m"
            | "--model"
            | "-s"
            | "--sandbox"
            | "-a"
            | "--ask-for-approval"
            | "--enable"
            | "--disable"
            | "--remote"
            | "--remote-auth-token-env"
            | "-i"
            | "--image"
            | "--local-provider"
    )
}

/// An argument such as `exec` can be a command or an option value. Keep
/// looking in that case. If the rest could run a server, neither the CLI
/// nor that server is established: the server word could be a prompt.
pub(crate) fn codex_mode(process: &ProcessInfo) -> CodexMode {
    if runtime(&process.executable) {
        return CodexMode::Helper("Codex node launcher");
    }
    let executable = file_name(&process.executable);
    let name = executable.strip_suffix(".exe").unwrap_or(&executable);
    if name != "codex" {
        return CodexMode::command(name.strip_prefix("codex-").unwrap_or(name));
    }
    if !arguments_known(&process.args) {
        return CodexMode::Unknown;
    }
    let mut args = process.args.iter().skip(1);
    // An unfamiliar option or an image list may consume more words up to the next option.
    let mut possible_value = false;
    // An earlier word could already have started a CLI command.
    let mut possible_cli = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--" => break,
            "--yolo"
            | "--dangerously-bypass-approvals-and-sandbox"
            | "--approve-for-me"
            | "--not-so-yolo"
            | "--dangerously-bypass-hook-trust"
            | "--oss"
            | "--worktree"
            | "--strict-config"
            | "--search"
            | "--no-alt-screen"
            | "--no-daemon" => {
                possible_value = false;
            }
            option if codex_takes_value(option) => {
                if args.next().is_none() {
                    return CodexMode::Unknown;
                }
                possible_value = matches!(option, "-i" | "--image");
            }
            _ if arg.starts_with('-') => {
                // Both --option=value and -mVALUE carry the value in this argument.
                let attached = arg.get(..2).is_some_and(codex_takes_value);
                possible_value = !attached && !arg.contains('=');
            }
            "exec" | "e" | "resume" | "fork" => {
                if !possible_value {
                    break;
                }
                possible_cli = true;
            }
            _ if may_be_command(arg) => {
                return if possible_cli || possible_value {
                    CodexMode::Unknown
                } else {
                    CodexMode::command(arg)
                };
            }
            _ => {}
        }
    }
    CodexMode::Cli
}

/// Whether a word has the form of a subcommand: lowercase letters, digits and
/// `-`. A one-word prompt can have it too.
pub(crate) fn may_be_command(word: &str) -> bool {
    word.starts_with(|c: char| c.is_ascii_lowercase())
        && word
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// The script a script runtime runs: its first argument that is not one of
/// its own options.
pub(crate) fn runtime_script(args: &[String]) -> Option<&str> {
    let mut args = args.iter().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            // These execute expressions or load arbitrary modules, not a known
            // provider script. Refuse rather than guess from another argument.
            "-e" | "--eval" | "-p" | "--print" | "--" => return None,
            "-r" | "--require" | "--import" | "--loader" | "--experimental-loader" => {
                args.next()?;
            }
            _ if arg.starts_with('-') => {}
            _ => return Some(arg),
        }
    }
    None
}

/// Why a process that passed the cheap name filter is still not a provider
/// candidate, when that is worth explaining. Unrelated runtimes return None.
pub fn rejected_candidate(process: &ProcessInfo) -> Option<(Provider, &'static str)> {
    if provider_for_process(process).is_some() {
        return None;
    }
    let executable = file_name(&process.executable);
    if is_claude_desktop(process) && executable.starts_with("claude") {
        return Some((
            Provider::Claude,
            "Claude desktop app process (Electron); not a Claude Code CLI session",
        ));
    }
    None
}

fn is_claude_desktop(process: &ProcessInfo) -> bool {
    let path = process
        .executable
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    path.split('/').any(|part| {
        matches!(
            part,
            "anthropicclaude" | "claude-desktop" | "claude.app" | "windowsapps"
        )
    }) || path.contains("/appdata/local/claude/")
        || path.contains("/programs/claude/")
        || path.contains("/program files/claude/")
        || process.args.iter().skip(1).any(|arg| {
            arg.starts_with("--type=")
                || arg.starts_with("--app-user-model-id=")
                || arg == "--electron"
        })
}

fn file_name(path: &Path) -> String {
    // Also handles synthetic Windows paths in Linux tests and vice versa.
    path.to_string_lossy()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

#[cfg(test)]
mod tests;
