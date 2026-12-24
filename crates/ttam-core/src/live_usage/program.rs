//! The providers' own programs: where they are, what they are started with and
//! when they are not to be started.

use super::process::ProcessTree;
use crate::antigravity_usage::QuotaReader;
use crate::model::Provider;
use crate::watch::{Subject, reading};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

/// The variables that would point `agy` at another home than the default
/// one, or have it save its sign-in in a file as it does over SSH.
pub(super) const AGY_ELSEWHERE: &[&str] = &[
    "ANTIGRAVITY_GEMINI_DIR",
    "GEMINI_DIR",
    "ANTIGRAVITY_APP_DATA_DIR",
    "SSH_CONNECTION",
    "SSH_CLIENT",
    "SSH_TTY",
];

/// Never `--bare`: it turns off the OAuth sign-in this query depends on.
const CLAUDE_ARGS: &[&str] = &[
    "--print",
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "--verbose",
    "--no-session-persistence",
    "--settings",
    r#"{"disableAllHooks":true}"#,
    "--setting-sources=",
    "--strict-mcp-config",
    "--mcp-config",
    r#"{"mcpServers":{}}"#,
    "--tools",
    "",
    "--no-chrome",
];
const CODEX_ARGS: &[&str] = &["app-server", "--listen", "stdio://"];

/// A provider whose own executable answers a usage query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Executable {
    Claude,
    Codex,
}

impl Executable {
    pub(super) fn provider(self) -> Provider {
        match self {
            Self::Claude => Provider::Claude,
            Self::Codex => Provider::Codex,
        }
    }

    /// The variable that points the executable at a home.
    pub(super) fn home_variable(self) -> &'static str {
        self.provider()
            .spec()
            .home_variable
            .expect("a provider asked through its executable selects a home by a variable")
    }
}

/// Antigravity's own program, started only so that it renews the default
/// home's expired sign-in: `agy models` does, without a model turn (agy
/// 1.5.15). What it prints and how it exits are not read.
#[derive(Clone)]
pub(super) struct Agy {
    pub(super) program: PathBuf,
    /// Before `models`: how a test starts its stand-in.
    #[cfg(test)]
    pub(super) args: Vec<OsString>,
    /// Stands in for TTAM's own environment, as [`Launcher::inherit`] does.
    #[cfg(test)]
    pub(super) inherit: Vec<(OsString, OsString)>,
    /// How many times a test's stand-in was started, also one ended before
    /// it could leave a mark.
    #[cfg(test)]
    pub(super) started: Arc<std::sync::atomic::AtomicUsize>,
}

impl Agy {
    /// Run `agy models` until it ends, `timeout` has passed or `cancel` is
    /// set, then end it with whatever it started.
    pub(super) fn renew(&self, timeout: Duration, cancel: crate::http::Cancel<'_>) {
        let mut command = Command::new(&self.program);
        #[cfg(test)]
        command
            .args(&self.args)
            .envs(self.inherit.iter().map(|(name, value)| (name, value)));
        command
            .arg("models")
            .current_dir(std::env::temp_dir())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .env(
                crate::platform::USAGE_QUERY_VARIABLE,
                crate::platform::USAGE_QUERY_MARK,
            );
        for name in AGY_ELSEWHERE {
            command.env_remove(name);
        }
        if crate::http::cancelled(cancel) {
            return;
        }
        let Ok(mut process) = ProcessTree::spawn(&mut command) else {
            return;
        };
        #[cfg(test)]
        self.started.fetch_add(1, Ordering::SeqCst);
        let started = Instant::now();
        while !process.exited() && started.elapsed() < timeout && !crate::http::cancelled(cancel) {
            thread::sleep(Duration::from_millis(25));
        }
        process.cleanup();
    }
}

/// How an Antigravity query may renew its home's expired sign-in.
pub(super) struct Renewal {
    pub(super) agy: Agy,
    pub(super) reader: Arc<QuotaReader>,
    pub(super) place: crate::antigravity_sign_in::Place,
    /// No start in the last [`super::AGY_RENEWAL_EVERY`].
    pub(super) due: bool,
}

#[derive(Clone)]
pub(super) struct Launcher {
    pub(super) child: Executable,
    pub(super) program: PathBuf,
    pub(super) args: Vec<OsString>,
    #[cfg(test)]
    pub(super) mock: Option<String>,
    /// Stands in for variables of TTAM's own environment, which a test
    /// cannot set without reaching every other test's children.
    #[cfg(test)]
    pub(super) inherit: Vec<(OsString, OsString)>,
}

pub(super) fn resolve_launcher(
    child: Executable,
    explicit: Option<&Path>,
    user_home: Option<&Path>,
) -> Result<Launcher, String> {
    let provider = child.provider();
    // Claude's native installer location, when PATH does not have it.
    let (args, installed) = match child {
        Executable::Claude => (
            CLAUDE_ARGS,
            Some(if cfg!(windows) {
                "claude.exe"
            } else {
                "claude"
            }),
        ),
        Executable::Codex => (CODEX_ARGS, None),
    };
    let program = if let Some(path) = explicit {
        resolve_candidate(Some(child), path).or_else(|| {
            (path.components().count() == 1)
                .then(|| find_on_path(Some(child), path.as_os_str()))
                .flatten()
        })
    } else {
        provider.spec().executable.and_then(|name| {
            find_on_path(Some(child), std::ffi::OsStr::new(name)).or_else(|| {
                resolve_candidate(Some(child), &user_home?.join(".local/bin").join(installed?))
            })
        })
    };
    program
        .map(|program| Launcher {
            child,
            program,
            args: args.iter().map(OsString::from).collect(),
            #[cfg(test)]
            mock: None,
            #[cfg(test)]
            inherit: Vec::new(),
        })
        .ok_or_else(|| {
            let (product, id) = (provider.spec().product, provider.id());
            format!(
                "{product} executable was not found. Name the native {product} executable with binary in [{id}] or --binary {id}=PATH."
            )
        })
}

/// The executable `name` on PATH. `child`: the provider whose npm shim is
/// followed to its native binary; `None` follows none.
pub(super) fn find_on_path(child: Option<Executable>, name: &std::ffi::OsStr) -> Option<PathBuf> {
    for directory in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).take(128)
    {
        // Do not execute a current-directory binary accidentally.
        if directory.as_os_str().is_empty() || !directory.is_absolute() {
            continue;
        }
        #[cfg(windows)]
        for extension in ["exe", "cmd", "ps1"] {
            let mut path = directory.join(name);
            if path.extension().is_none() {
                path.set_extension(extension);
            }
            if let Some(program) = resolve_candidate(child, &path) {
                return Some(program);
            }
        }
        #[cfg(not(windows))]
        if let Some(program) = resolve_candidate(child, &directory.join(name)) {
            return Some(program);
        }
    }
    None
}

pub(super) fn resolve_candidate(child: Option<Executable>, path: &Path) -> Option<PathBuf> {
    reading(Subject::Folder(path.parent().unwrap_or(path)), || {
        resolve_in(child, path)
    })
}

#[cfg_attr(not(windows), allow(unused_variables))]
fn resolve_in(child: Option<Executable>, path: &Path) -> Option<PathBuf> {
    if !path.is_file() {
        return None;
    }
    #[cfg(windows)]
    {
        let extension = path.extension()?.to_string_lossy().to_ascii_lowercase();
        if extension == "cmd" || extension == "ps1" || extension == "js" {
            // npm shell shims are never passed to cmd.exe or PowerShell. Find
            // their packaged native binary in known layouts instead.
            return match child? {
                Executable::Claude => claude_npm_binary(path.parent()?),
                Executable::Codex => native_npm_binary(path.parent()?),
            };
        }
        if extension != "exe" {
            return None;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if path.metadata().ok()?.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    std::fs::canonicalize(path).ok()
}

/// The native executable an npm install of Claude Code ships beside its
/// shims. A JavaScript-only install is not run: set `binary` in `[claude]`.
#[cfg(windows)]
fn claude_npm_binary(directory: &Path) -> Option<PathBuf> {
    [
        directory.join("node_modules/@anthropic-ai/claude-code/bin/claude.exe"),
        directory.join("bin/claude.exe"),
    ]
    .into_iter()
    .find(|candidate| candidate.is_file())
    .and_then(|candidate| std::fs::canonicalize(candidate).ok())
}

#[cfg(windows)]
fn native_npm_binary(directory: &Path) -> Option<PathBuf> {
    #[cfg(target_arch = "aarch64")]
    let (package, triple) = ("codex-win32-arm64", "aarch64-pc-windows-msvc");
    #[cfg(not(target_arch = "aarch64"))]
    let (package, triple) = ("codex-win32-x64", "x86_64-pc-windows-msvc");
    for base in [
        directory.join("node_modules/@openai/codex"),
        directory.join(".."),
        directory.to_path_buf(),
    ] {
        for vendor in [
            base.join(format!("node_modules/@openai/{package}/vendor/{triple}")),
            base.join(format!("vendor/{triple}")),
        ] {
            for layout in ["bin/codex.exe", "codex/codex.exe"] {
                let candidate = vendor.join(layout);
                if candidate.is_file() {
                    return std::fs::canonicalize(candidate).ok();
                }
            }
        }
    }
    None
}

/// Why TTAM may not start a provider's program in a home.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NoProgram {
    /// `programs` is off for the provider.
    Off,
    /// The home was found only from a running process, and may be another
    /// program's scratch folder that the program would write to.
    Found,
}

/// What the row says of a home that only the provider's program could ask,
/// which `why` keeps from starting.
pub(super) fn not_started(provider: Provider, why: NoProgram) -> String {
    match why {
        NoProgram::Off => format!(
            "{} is not started: provider programs are turned off.",
            provider.spec().product
        ),
        NoProgram::Found => found_only(provider),
    }
}

/// Why a home found only from a running process, which may be another
/// program's scratch folder, is not asked through `provider`'s program, and
/// how the user has it asked.
pub(super) fn found_only(provider: Provider) -> String {
    format!(
        "{} is not started in a home TTAM found only from a running process. Add the home with {} to have its usage asked.",
        provider.spec().product,
        crate::homes::how_to_add(provider),
    )
}

/// Whether Claude Code, started by `launcher`, fetches nothing, so renews
/// no sign-in: it answers from its cache under this variable.
pub(super) fn offline(launcher: &Launcher) -> bool {
    const NAME: &str = "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC";
    #[cfg(test)]
    if launcher
        .inherit
        .iter()
        .any(|(name, value)| name == NAME && !value.is_empty())
    {
        return true;
    }
    #[cfg(not(test))]
    let _ = launcher;
    std::env::var_os(NAME).is_some_and(|value| !value.is_empty())
}
