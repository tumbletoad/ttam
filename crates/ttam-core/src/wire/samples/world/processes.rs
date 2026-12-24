use super::{HOUR, MIN, NOW, Process, SESSION, Style};
use crate::model::*;
use std::path::{Path, PathBuf};

/// The CLI's install, a version folder as its launcher names one.
const CURSOR_INSTALL: &str = "cursor-agent/versions/2026.11.22-e9042b2";

/// The invented processes: the writer and a second CLI of the Claude
/// conversation, the Codex app server and a Codex helper, a Claude desktop
/// process, which is no candidate, the Antigravity ACP server, the Cursor
/// CLI with its worker server and a second Cursor CLI, a Claude CLI that
/// waits for its first prompt ([`WAITING`]), and the Grok TUI ([`GROK`]).
pub(super) fn processes(style: &Style, project: &str, claude: &Path) -> Vec<Process> {
    let bin = |name: &str| {
        PathBuf::from(if style.windows {
            style.path(&format!(".local/bin/{name}.exe"))
        } else {
            style.path(&format!(".local/bin/{name}"))
        })
    };
    let install = if style.windows {
        style.path(&format!("AppData/Local/{CURSOR_INSTALL}"))
    } else {
        style.path(&format!(".local/share/{CURSOR_INSTALL}"))
    };
    let cursor_node = PathBuf::from(if style.windows {
        format!("{install}\\node.exe")
    } else {
        format!("{install}/node")
    });
    let cursor_script = if style.windows {
        format!("{install}\\index.js")
    } else {
        format!("{install}/index.js")
    };
    let desktop = PathBuf::from(if style.windows {
        style.path("AppData/Local/AnthropicClaude/app-1.0.0/claude.exe")
    } else {
        "/opt/claude-desktop/claude".into()
    });
    let process =
        |pid: u32, n: u64, executable: PathBuf, args: &[&str], started: u64, mib: u64, cpu: f32| {
            Process {
                info: ProcessInfo {
                    cwd: Some(PathBuf::from(project)),
                    started_at_ms: started,
                    start_uncertainty_ms: if style.windows { 0 } else { 10 },
                    rss_bytes: mib * 1024 * 1024,
                    ..ProcessInfo::new(
                        style.key(pid, n),
                        executable,
                        args.iter().map(|arg| (*arg).into()).collect(),
                    )
                },
                cpu,
            }
        };
    let mut writer = process(
        4242,
        11,
        bin("claude"),
        &["claude"],
        NOW - 90 * MIN,
        412,
        23.5,
    );
    let mut reader = process(
        4343,
        22,
        bin("claude"),
        &["claude", "--resume", SESSION],
        NOW - 20 * MIN,
        380,
        0.0,
    );
    let mut waiting = process(
        4444,
        99,
        bin("claude"),
        &["claude"],
        NOW - 30 * MIN,
        190,
        0.0,
    );
    // Their environment names the home they use.
    for cli in [&mut writer, &mut reader, &mut waiting] {
        cli.info.provider_home = Some(crate::model::ProcessHome::Resolved(claude.into()));
    }
    vec![
        writer,
        reader,
        process(
            7700,
            33,
            bin("codex"),
            &["codex", "app-server"],
            NOW - 5 * HOUR,
            340,
            6.8,
        ),
        process(
            7690,
            44,
            bin("codex"),
            &["codex", "daemon"],
            NOW - 5 * HOUR,
            24,
            0.0,
        ),
        process(5100, 5, desktop, &["claude"], NOW - 6 * HOUR, 210, 0.4),
        // T3 Code runs the Antigravity conversation through the ACP server.
        // Only Windows proves which program started it.
        Process {
            info: ProcessInfo {
                parent_pid: Some(3900),
                launcher: style.windows.then(|| "T3 Code.exe".into()),
                ..process(
                    6100,
                    55,
                    bin("agy"),
                    &["agy", "acp"],
                    NOW - 2 * HOUR - MIN,
                    290,
                    3.1,
                )
                .info
            },
            cpu: 3.1,
        },
        // The Cursor CLI, which runs its chat, and the worker server it
        // starts beside itself.
        // Their environment names the Cursor home, which the machine sets.
        process(
            9310,
            66,
            cursor_node.clone(),
            &[&cursor_node.to_string_lossy(), &cursor_script],
            NOW - 45 * MIN,
            310,
            2.4,
        ),
        process(
            9311,
            77,
            cursor_node.clone(),
            &[
                &cursor_node.to_string_lossy(),
                &cursor_script,
                "worker-server",
            ],
            NOW - 45 * MIN,
            118,
            0.3,
        ),
        // A Cursor CLI before its first prompt, which holds no chat file.
        process(
            9330,
            88,
            cursor_node.clone(),
            &[&cursor_node.to_string_lossy(), &cursor_script],
            NOW - 2 * MIN,
            140,
            0.0,
        ),
        waiting,
        process(9410, 110, bin("grok"), &["grok"], NOW - 41 * MIN, 260, 4.2),
    ]
}

// Positions used to assign homes, register sessions and identify owners.
pub(super) const WRITER: usize = 0;
pub(super) const CODEX_SERVER: usize = 2;
pub(super) const ANTIGRAVITY_SERVER: usize = 5;
pub(super) const CURSOR_CLI: usize = 6;
pub(super) const WAITING: usize = 9;
pub(super) const GROK: usize = 10;
