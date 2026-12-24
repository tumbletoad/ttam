//! What an `agy` process is, by its arguments and the process that started
//! it.

use crate::model::{ProcessInfo, Provider};
use std::path::{Component, Path, PathBuf};

/// How an `agy` process runs, by its arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The CLI, interactive or in print mode: it runs its own conversations.
    Cli,
    /// `agy acp`: an Agent Client Protocol server for the client that
    /// started it, which may serve several sessions.
    AcpServer {
        /// `--process-per-session`: each session runs in a worker.
        per_session: bool,
    },
    /// `agy acp --worker`: one session for an ACP server.
    AcpWorker,
    /// Another subcommand, such as `models`, or arguments not understood.
    Command,
    /// The arguments could not be read whole, so any of these.
    Unknown,
}

/// The options that take a value, the CLI's and those `acp` passes its
/// workers, which may also stand before the subcommand. One written as
/// `--name=value` takes none from the next argument.
const VALUE_OPTIONS: &[&str] = &[
    "add-dir",
    "agent",
    "app-data-dir",
    "app_data_dir",
    "gemini-dir",
    "gemini_dir",
    "conversation",
    "effort",
    "input-format",
    "json-schema",
    "log-file",
    "mode",
    "model",
    "output-format",
    "p",
    "print",
    "prompt",
    "print-timeout",
    "project",
    "i",
    "prompt-interactive",
    "settings",
];

/// An option's name, without its dashes and an `=value`.
fn option(arg: &str) -> Option<(&str, bool)> {
    let name = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'))?;
    if name.is_empty() {
        return None;
    }
    Some(match name.split_once('=') {
        Some((name, _)) => (name, true),
        None => (name, false),
    })
}

pub fn mode(args: &[String]) -> Mode {
    if !crate::platform::arguments_known(args) {
        return Mode::Unknown;
    }
    // A subcommand's options may also stand before it.
    let mut names = Vec::new();
    let mut args = args.iter().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--" {
            return Mode::Command;
        }
        match option(arg) {
            Some((name, inline)) => {
                if !inline && VALUE_OPTIONS.contains(&name) && args.next().is_none() {
                    return Mode::Command;
                }
                names.push(name);
            }
            None if arg == "acp" => {
                names.extend(
                    args.take_while(|arg| *arg != "--")
                        .filter_map(|arg| option(arg))
                        .map(|o| o.0),
                );
                return if names.contains(&"worker") {
                    Mode::AcpWorker
                } else {
                    Mode::AcpServer {
                        per_session: names.contains(&"process-per-session"),
                    }
                };
            }
            None => return Mode::Command,
        }
    }
    Mode::Cli
}

/// The value of the ACP option `names` names, as `--name value` or
/// `--name=value`, before or after the subcommand.
fn acp_value<'a>(args: &'a [String], names: &[&str]) -> Option<&'a str> {
    let mut args = args.iter().skip(1).take_while(|arg| *arg != "--");
    let mut found = None;
    while let Some(arg) = args.next() {
        let Some(name) = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-')) else {
            continue;
        };
        match name.split_once('=') {
            Some((name, value)) if names.contains(&name) => found = Some(value),
            None if names.contains(&name) => found = args.next().map(String::as_str),
            _ => {}
        }
    }
    found
}

/// The home an `agy` process uses, before it is resolved: `--app-data-dir`
/// (`antigravity-cli`) beneath `--gemini-dir` (`.gemini`), which a relative
/// value puts in its user home. The CLI takes neither, and the ACP server
/// passes both to its workers. The data directory goes beneath the Gemini
/// directory also when it is absolute.
pub fn process_home(args: &[String], user_home: Option<&Path>) -> Option<PathBuf> {
    let (gemini, app) = match mode(args) {
        Mode::AcpServer { .. } | Mode::AcpWorker => (
            acp_value(args, &["gemini-dir", "gemini_dir"]).unwrap_or(".gemini"),
            acp_value(args, &["app-data-dir", "app_data_dir"]).unwrap_or("antigravity-cli"),
        ),
        Mode::Cli | Mode::Command => (".gemini", "antigravity-cli"),
        Mode::Unknown => return None,
    };
    let gemini = Path::new(gemini);
    let mut home = if gemini.is_absolute() {
        gemini.to_path_buf()
    } else {
        user_home?.join(gemini)
    };
    let app: Vec<_> = Path::new(app)
        .components()
        .filter_map(|part| match part {
            Component::Normal(part) => Some(part),
            _ => None,
        })
        .collect();
    if app.is_empty() {
        return None;
    }
    home.extend(app);
    Some(home)
}

/// A process label as the helpers list and kill show it.
pub fn label(process: &ProcessInfo) -> &'static str {
    match mode(&process.args) {
        Mode::Cli => "Antigravity CLI",
        Mode::AcpServer { .. } => "Antigravity ACP server",
        Mode::AcpWorker => "Antigravity ACP worker",
        Mode::Command => "Antigravity command",
        Mode::Unknown => "Antigravity process",
    }
}

/// Where a session runs, and the evidence that named it or why it is
/// unknown: the CLI, or for an ACP session the program that started its
/// server.
pub(super) fn surface(
    process: &ProcessInfo,
    processes: &[ProcessInfo],
) -> (Option<String>, Option<String>) {
    let host = |server: &ProcessInfo, worker: bool| {
        let of = if worker {
            "worker of an agy acp server"
        } else {
            "agy acp server"
        };
        match server.launcher.as_deref().and_then(host_name) {
            Some((surface, name)) => (surface, format!("{of} started by {name:?}")),
            None => (
                "acp".to_owned(),
                format!("{of}; the program that started it is not known"),
            ),
        }
    };
    let (surface, source) = match mode(&process.args) {
        Mode::Cli => ("cli".into(), "agy process without a subcommand".into()),
        Mode::AcpServer { .. } => host(process, false),
        Mode::AcpWorker => {
            // A process that holds the worker's parent PID but was created
            // after the worker took it over from the worker's exited server.
            // A FILETIME orders the two exactly; Linux start ticks only to
            // the tick, within which a server can start its worker.
            let before = |server: &ProcessInfo| {
                if cfg!(windows) {
                    server.key.started < process.key.started
                } else {
                    server.key.started <= process.key.started
                }
            };
            let server = processes.iter().find(|server| {
                Some(server.key.pid) == process.parent_pid
                    && matches!(mode(&server.args), Mode::AcpServer { .. })
                    && crate::platform::provider_for_process(server) == Some(Provider::Antigravity)
                    && before(server)
            });
            match server {
                Some(server) => host(server, true),
                None => (
                    "acp".into(),
                    "worker of an agy acp server that is not known".into(),
                ),
            }
        }
        Mode::Command => return (None, None),
        Mode::Unknown => {
            return (
                None,
                Some("the agy process's arguments could not be read, so whether it is the CLI or an ACP server is not known".into()),
            );
        }
    };
    (Some(surface), Some(source))
}

/// A program's executable name as a surface: without its extension and a
/// trailing note in parentheses, lowercase, words joined by `-`
/// (`T3 Code (Beta).exe` gives `t3-code`). Also the cleaned name.
pub(crate) fn host_name(name: &str) -> Option<(String, String)> {
    let name: String = crate::model::clean_text(name.trim())
        .chars()
        .take(64)
        .collect();
    let stem = name
        .strip_suffix(".exe")
        .or_else(|| name.strip_suffix(".EXE"))
        .unwrap_or(&name);
    let stem = match stem.trim_end().strip_suffix(')') {
        Some(rest) => rest.rsplit_once('(').map_or(stem, |(head, _)| head),
        None => stem,
    };
    let surface = stem
        .split(|c: char| c.is_whitespace() || c == '_')
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_lowercase();
    (!surface.is_empty()).then(|| (surface, name.clone()))
}

#[cfg(test)]
mod tests {
    use super::super::tests::{args, process};
    use super::*;

    #[test]
    fn the_arguments_tell_the_cli_from_the_acp_server_and_its_workers() {
        for (line, expected) in [
            (&["agy"][..], Mode::Cli),
            (&["agy", "--model", "acp"], Mode::Cli),
            (&["agy", "-p=", "--output-format", "stream-json"], Mode::Cli),
            (&["agy", "--dangerously-skip-permissions"], Mode::Cli),
            (&["agy", "acp"], Mode::AcpServer { per_session: false }),
            // An option whose value is empty, as the kernel keeps it.
            (
                &["agy", "--log-file", "", "acp"],
                Mode::AcpServer { per_session: false },
            ),
            (
                &["agy", "acp", "--process-per-session"],
                Mode::AcpServer { per_session: true },
            ),
            (
                &["agy.exe", "acp", "--worker", "--gemini_dir=.gemini"],
                Mode::AcpWorker,
            ),
            // Its options count on either side of the subcommand, and not
            // after `--`.
            (&["agy", "--worker", "acp"], Mode::AcpWorker),
            (
                &["agy", "--process-per-session", "acp"],
                Mode::AcpServer { per_session: true },
            ),
            (
                &["agy", "acp", "--", "--worker"],
                Mode::AcpServer { per_session: false },
            ),
            (&["agy", "models"], Mode::Command),
            (&["agy", "remote-control", "start"], Mode::Command),
            (&["agy", "--", "acp"], Mode::Command),
            // A value option without its value is not understood.
            (&["agy", "--model"], Mode::Command),
            // Windows gives no arguments for a process whose command line
            // it cannot read, and a list the scan cut may hide a subcommand.
            (&[], Mode::Unknown),
            (
                &vec!["--dangerously-skip-permissions"; crate::platform::MAX_ARGUMENTS][..],
                Mode::Unknown,
            ),
        ] {
            assert_eq!(mode(&args(line)), expected, "{line:?}");
        }
    }

    #[test]
    fn a_home_is_the_data_directory_beneath_the_gemini_directory() {
        let user = Path::new("/home/synthetic");
        let home = |line: &[&str]| process_home(&args(line), Some(user));
        let default = user.join(".gemini").join("antigravity-cli");
        assert_eq!(home(&["agy"]), Some(default.clone()));
        // The CLI takes neither option.
        assert_eq!(
            home(&["agy", "--gemini-dir", "/elsewhere"]),
            Some(default.clone())
        );
        assert_eq!(
            home(&[
                "agy",
                "acp",
                "--gemini-dir",
                "/srv/profile",
                "--app-data-dir",
                "antigravity-acp"
            ]),
            Some(PathBuf::from("/srv/profile").join("antigravity-acp"))
        );
        assert_eq!(
            home(&["agy", "--gemini-dir", "/srv/profile", "acp"]),
            Some(PathBuf::from("/srv/profile").join("antigravity-cli"))
        );
        assert_eq!(
            home(&[
                "agy",
                "acp",
                "--worker",
                "--gemini_dir=.gemini",
                "--app_data_dir=antigravity-cli"
            ]),
            Some(default)
        );
        // Beneath, also when absolute.
        assert_eq!(
            home(&[
                "agy",
                "acp",
                "--gemini-dir=/srv/p",
                "--app-data-dir=/data/x"
            ]),
            Some(PathBuf::from("/srv/p").join("data").join("x"))
        );
        assert_eq!(process_home(&args(&["agy"]), None), None);
    }

    #[test]
    fn an_acp_session_is_named_after_the_program_that_started_its_server() {
        let name = |process: &ProcessInfo, processes: &[ProcessInfo]| surface(process, processes).0;
        let cli = process(10, &["agy"], Some((5, "pwsh.exe")));
        assert_eq!(name(&cli, &[]).as_deref(), Some("cli"));
        let server = process(20, &["agy", "acp"], Some((7, "T3 Code (Beta).exe")));
        let (named, source) = surface(&server, &[]);
        assert_eq!(named.as_deref(), Some("t3-code"));
        let source = source.unwrap();
        assert!(source.contains("\"T3 Code (Beta).exe\""), "{source}");
        let front = process(
            30,
            &["agy", "acp", "--process-per-session"],
            Some((8, "zed")),
        );
        let worker = process(31, &["agy", "acp", "--worker"], Some((30, "agy.exe")));
        let processes = [front, worker.clone()];
        assert_eq!(name(&worker, &processes).as_deref(), Some("zed"));
        // A server whose parent is not known, and a worker without its server.
        let orphan = process(40, &["agy", "acp"], None);
        assert_eq!(name(&orphan, &[]).as_deref(), Some("acp"));
        assert_eq!(name(&worker, &[]).as_deref(), Some("acp"));
        // A server created after the worker, within the same millisecond,
        // took over the PID of the worker's exited server: it is not the
        // worker's.
        let stray = process(33, &["agy", "acp", "--worker"], Some((34, "agy.exe")));
        let later = process(
            34,
            &["agy", "acp", "--process-per-session"],
            Some((8, "zed")),
        );
        assert_eq!(later.started_at_ms, stray.started_at_ms);
        assert_eq!(
            name(&stray, &[later, stray.clone()]).as_deref(),
            Some("acp")
        );
        assert_eq!(
            surface(&process(50, &["agy", "models"], None), &[]),
            (None, None)
        );
        // Arguments that could not be read tell nothing.
        let (unknown, why) = surface(&process(60, &[], Some((5, "pwsh.exe"))), &[]);
        assert_eq!(unknown, None);
        assert!(why.unwrap().contains("not known"));
    }
}
