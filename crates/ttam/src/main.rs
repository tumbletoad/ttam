use anyhow::Result;
use clap::{
    Args, CommandFactory, FromArgMatches, Parser, Subcommand,
    builder::{OsStringValueParser, TypedValueParser},
    error::ErrorKind,
    parser::ValueSource,
};
use std::{
    io::{self, IsTerminal, Write},
    panic::{self, AssertUnwindSafe},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
use ttam::{
    config::Config,
    once::Report,
    ui::{self, UiOptions},
};
use ttam_core::{
    collector::{Collector, LatestSnapshot, start_worker},
    demo,
    live_usage::Admission,
    model::Snapshot,
    settings::{BinaryArg, Given, HomeArg},
    watch::{GIVE_UP, Watch, collecting},
};
#[derive(Parser)]
#[command(
    name = "ttam",
    version,
    about = "Your coding agents at a glance",
    long_about = long_about(),
    max_term_width = 100
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    options: Options,
}
/// The headings of the options in the help.
const OUTPUT: &str = "Output";
const HOMES: &str = "Homes and configuration";
const USAGE: &str = "Account usage";
/// The options, before or after the subcommand. Each command declares them
/// all, and [`parse`] merges both sides, as clap's global options keep only
/// the occurrences after the subcommand, and refuses what [`uses`] does not
/// list.
#[derive(Args, Default)]
struct Options {
    /// Time between collections (default 1, on Windows 3).
    ///
    /// Between 0.25 and 60 seconds.
    #[arg(short = 'i', long, value_name = "SECONDS", value_parser = interval_seconds)]
    interval: Option<f64>,
    /// Colours of the live view: auto, dark, light or ansi.
    ///
    /// Auto follows the terminal's background where it can be told.
    #[arg(long, value_parser = ["auto", "dark", "light", "ansi"], hide_possible_values = true)]
    theme: Option<String>,
    /// Show invented data and read no process or agent home.
    #[arg(long)]
    demo: bool,
    /// Print one snapshot as text, then exit.
    ///
    /// What TTAM does by itself where its output is not a terminal.
    #[arg(long, help_heading = OUTPUT)]
    once: bool,
    /// Print each snapshot as text in place of the live view.
    #[arg(long, help_heading = OUTPUT)]
    plain: bool,
    /// Print one JSON document, then exit.
    ///
    /// The snapshot, or the report of `explain` or `usage`.
    #[arg(long, help_heading = OUTPUT)]
    json: bool,
    /// Configuration file (default ~/.ttam/config.toml).
    #[arg(long, value_name = "FILE", help_heading = HOMES)]
    config: Option<PathBuf>,
    #[arg(
        long,
        value_name = "ID:LABEL=PATH",
        help_heading = HOMES,
        help = "Add a home, such as claude:work=/srv/claude",
        long_help = home_help(),
        value_parser = OsStringValueParser::new().try_map(|v| HomeArg::parse(&v))
    )]
    home: Vec<HomeArg>,
    /// Ask the providers how much of each plan is used.
    ///
    /// The live view, `ttam web` and `ttam usage` do so by default, and `ttam
    /// query` for a request with `"usage":"live"`. With this option `ttam
    /// stream` and the reports that print once do so too. It overrides
    /// `[usage] live = false`. No model call is made. A provider with
    /// `usage = false` in its table stays off.
    #[arg(long, help_heading = USAGE)]
    live_usage: bool,
    /// Ask no provider, whatever `[usage] live` says.
    #[arg(long, help_heading = USAGE)]
    no_live_usage: bool,
    /// Make no request of TTAM's own with a saved sign-in.
    ///
    /// Whatever `[usage] requests` says. Claude is then asked by Claude Code
    /// alone, and Antigravity, Cursor and Grok not at all.
    #[arg(long, help_heading = USAGE)]
    no_usage_requests: bool,
    /// Start no program of a provider.
    ///
    /// Neither to ask usage nor to renew a sign-in, whatever `[usage] programs`
    /// says. Claude is then asked by request alone, and Codex not at all.
    #[arg(long, help_heading = USAGE)]
    no_usage_programs: bool,
    /// Read sign-ins from the macOS keychain (the default).
    ///
    /// Those that Claude Code, Antigravity and the Cursor CLI keep in the login
    /// keychain, through Apple's security tool, also when
    /// `[usage] keychain = false`.
    #[arg(long, help_heading = USAGE)]
    keychain: bool,
    /// Read no sign-in from the macOS keychain.
    ///
    /// Whatever `[usage] keychain` says.
    #[arg(long, help_heading = USAGE)]
    no_keychain: bool,
    #[arg(
        long,
        value_name = "ID=PATH",
        help_heading = USAGE,
        help = binary_help(),
        long_help = binary_help() + ", in place of the one found. Once per provider.",
        value_parser = OsStringValueParser::new().try_map(|v| BinaryArg::parse(&v))
    )]
    binary: Vec<BinaryArg>,
    /// `home` and `binary` as the whole command line gives them, once
    /// [`parse`] has checked them.
    #[arg(skip)]
    given: Given,
}
impl Options {
    /// `self`, given before the subcommand, and `after` as one command line:
    /// repeatable options collect both sides, the others count once.
    fn merge(self, after: Self) -> Result<Self, String> {
        fn once<T>(name: &str, before: Option<T>, after: Option<T>) -> Result<Option<T>, String> {
            match (before, after) {
                (Some(_), Some(_)) => Err(format!(
                    "the argument '{name}' cannot be used multiple times"
                )),
                (before, after) => Ok(before.or(after)),
            }
        }
        let flag = |name: &str, before: bool, after: bool| {
            once(name, before.then_some(()), after.then_some(())).map(|set| set.is_some())
        };
        let mut home = self.home;
        home.extend(after.home);
        let mut binary = self.binary;
        binary.extend(after.binary);
        let merged = Self {
            once: flag("--once", self.once, after.once)?,
            json: flag("--json", self.json, after.json)?,
            plain: flag("--plain", self.plain, after.plain)?,
            demo: flag("--demo", self.demo, after.demo)?,
            interval: once("--interval <SECONDS>", self.interval, after.interval)?,
            config: once("--config <FILE>", self.config, after.config)?,
            home,
            live_usage: flag("--live-usage", self.live_usage, after.live_usage)?,
            no_live_usage: flag("--no-live-usage", self.no_live_usage, after.no_live_usage)?,
            no_usage_requests: flag(
                "--no-usage-requests",
                self.no_usage_requests,
                after.no_usage_requests,
            )?,
            no_usage_programs: flag(
                "--no-usage-programs",
                self.no_usage_programs,
                after.no_usage_programs,
            )?,
            keychain: flag("--keychain", self.keychain, after.keychain)?,
            no_keychain: flag("--no-keychain", self.no_keychain, after.no_keychain)?,
            binary,
            theme: once("--theme <THEME>", self.theme, after.theme)?,
            given: Given::default(),
        };
        for (first, second, both) in [
            ("--json", "--once", merged.json && merged.once),
            (
                "--live-usage",
                "--no-live-usage",
                merged.live_usage && merged.no_live_usage,
            ),
            ("--live-usage", "--demo", merged.live_usage && merged.demo),
            ("--config", "--demo", merged.config.is_some() && merged.demo),
            ("--home", "--demo", !merged.home.is_empty() && merged.demo),
            (
                "--binary",
                "--demo",
                !merged.binary.is_empty() && merged.demo,
            ),
            (
                "--keychain",
                "--no-keychain",
                merged.keychain && merged.no_keychain,
            ),
        ] {
            if both {
                return Err(format!(
                    "the argument '{first}' cannot be used with '{second}'"
                ));
            }
        }
        Ok(merged)
    }
}
/// Whether `command` does anything with `option`, by their names in clap.
/// The live view and the plain snapshots, which have no command, use all.
fn uses(command: &str, option: &str) -> bool {
    match option {
        "once" | "plain" | "theme" => false,
        "json" => matches!(command, "doctor" | "explain" | "usage"),
        "demo" => matches!(command, "doctor" | "usage" | "web"),
        "interval" => matches!(command, "stream" | "web"),
        "live_usage" | "no_live_usage" | "no_usage_requests" | "no_usage_programs" | "keychain"
        | "no_keychain" | "binary" => command != "kill",
        _ => true,
    }
}
/// The command line, in which the help of a command lists what it uses.
fn command_line() -> clap::Command {
    Cli::command().mut_subcommands(|command| {
        let name = command.get_name().to_owned();
        command.mut_args(|arg| {
            let used = uses(&name, arg.get_id().as_str());
            arg.hide(!used)
        })
    })
}
/// The subcommand and the options of the whole command line.
fn parse<I, T>(args: I) -> Result<(Option<Command>, Options), clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let matches = command_line().try_get_matches_from(args)?;
    let mut cli = Cli::from_arg_matches(&matches)?;
    let after = cli
        .command
        .as_mut()
        .map(Command::take_options)
        .unwrap_or_default();
    let conflict = |message: String| Cli::command().error(ErrorKind::ArgumentConflict, message);
    let mut options = cli.options.merge(after).map_err(conflict)?;
    options.given = Given::new(options.home.clone(), options.binary.clone())
        .map_err(|error| conflict(error.to_string()))?;
    if let Some((command, after)) = matches.subcommand() {
        for side in [&matches, after] {
            for option in side.ids().map(clap::Id::as_str) {
                let given = || side.value_source(option) == Some(ValueSource::CommandLine);
                if !uses(command, option) && given() {
                    let option = option.replace('_', "-");
                    return Err(conflict(format!(
                        "the argument '--{option}' cannot be used with 'ttam {command}'"
                    )));
                }
            }
        }
    }
    Ok((cli.command, options))
}
/// `--interval`, held to the range of `interval_seconds` while the command
/// line is parsed.
fn interval_seconds(value: &str) -> Result<f64, String> {
    let seconds = value
        .parse()
        .map_err(|_| format!("{value:?} is not a number of seconds"))?;
    ttam_core::settings::interval(seconds).map_err(|error| error.to_string())?;
    Ok(seconds)
}
fn long_about() -> String {
    format!(
        "Local monitoring of {} sessions, and the plan usage of {} accounts. The live view also queries account usage (turn off with --no-live-usage), and `ttam usage` queries it once. Other one-shot modes are passive. `ttam query` and `ttam stream` serve other programs in JSON Lines and never act, and `ttam web` serves the live view to a browser on this machine. The one agent control is ending a session's process: `ttam kill`, x in the live view or the page of `ttam web`, always after confirmation. No model calls.",
        ttam_core::providers::joined(|spec| spec.product, "and"),
        ttam_core::providers::joined(|spec| spec.label, "and"),
    )
}
fn home_help() -> String {
    let ids = ttam_core::providers::joined_where(|p| p.spec().takes_homes(), |spec| spec.id, "or");
    format!(
        "Add a home, such as claude:work=/srv/claude.

First the agent app, which is {ids}, then the label to show and the folder. Repeat for more."
    )
}
fn binary_help() -> String {
    let ids =
        ttam_core::providers::joined_where(|p| p.spec().executable.is_some(), |spec| spec.id, "or");
    format!("Native program of {ids} to ask with")
}
fn usage_about() -> String {
    let named = |keep: fn(ttam_core::model::Provider) -> bool| {
        ttam_core::providers::joined_where(keep, |spec| spec.label, "and")
    };
    format!(
        "Print how much of each account's plan is used.

One block per account, with the lines that U shows in the live view: plan, status, each usage window (five hours, week, month, and any limit on part of the account, named by its scope) with the share used and when it resets, credits, a Claude account's usage resets and how old the reading is. Homes signed in to one account share a block. Claude accounts are queried live by Claude's usage service with the saved sign-in, and by Claude Code only where that sign-in may not be used, the service cannot be reached or the sign-in has to be renewed. {} accounts are queried by the provider's own executable. Such a process is private and short-lived, sends no message and creates no model turn, and the report can take up to about 25 seconds. {} accounts are queried by one request to the provider's usage service with the saved sign-in, which is never refreshed, and so are a Claude account's usage resets. --no-usage-requests or `[usage] requests = false` makes no such request: Claude is then asked by Claude Code alone, without its resets, and {} not at all. --no-usage-programs or `[usage] programs = false` starts no provider process: Claude is then asked by request alone, and {} not at all. `requests = false` or `programs = false` in `[claude]` does either for Claude alone. --cached, --no-live-usage or `[usage] live = false` read only what the providers cached, start no process and make no request, and `usage = false` in a provider's table does so for that provider. {} keep no cache, so their accounts are then not listed. With --json, prints a versioned JSON report with coverage diagnostics; as text, coverage warnings go to stderr. Collects no session rows, though Codex's cached rate limits are read from its session files. Exits with 3 when a listed home has neither a reading nor an answer that its account has no plan usage, or no home is listed, and with 4 when it gave up on a read that did not answer for 30 seconds.",
        named(|p| p.spec().executable.is_some() && p != ttam_core::model::Provider::Claude),
        named(|p| p.spec().executable.is_none()),
        named(|p| p.spec().executable.is_none()),
        named(|p| p.spec().executable.is_some() && p != ttam_core::model::Provider::Claude),
        named(|p| !ttam_core::account_usage::reads_passively(p)),
    )
}
#[derive(Subcommand)]
enum Command {
    /// List each home, how many sessions of it are shown, and coverage gaps.
    Doctor {
        #[command(flatten)]
        options: Options,
    },
    /// Explain why each session candidate is shown, rejected or unknown.
    ///
    /// Passive, like doctor. Covers live processes, session registrations,
    /// children and owners, plus missing or unreadable sources. With --json,
    /// prints a versioned JSON report.
    Explain {
        /// Limit to one row ID, session ID (or prefix) or PID.
        id: Option<String>,
        #[command(flatten)]
        options: Options,
    },
    /// End one agent session's own process, after confirmation.
    ///
    /// Takes a row ID, session ID (or unique prefix) or PID, as explain does.
    /// A number is always a PID. Shows what it will end and asks "Kill? [y/N]" on the terminal. Refuses
    /// subagents, workflow members and threads hosted in a shared process,
    /// processes shared by several sessions, unverified rows, and this
    /// monitor. PID and native creation time are checked again immediately
    /// before acting. Unix sends SIGTERM, or SIGKILL with --force. Windows has
    /// only forced termination.
    Kill {
        /// Row ID, session ID (or unique prefix) or PID.
        id: String,
        /// Send SIGKILL instead of SIGTERM (Unix). Windows always forces.
        #[arg(long)]
        force: bool,
        /// Confirm without a prompt, also when input is not a terminal.
        #[arg(long)]
        yes: bool,
        #[command(flatten)]
        options: Options,
    },
    /// Print how much of each account's plan is used.
    #[command(long_about = usage_about())]
    Usage {
        /// Show saved readings only.
        ///
        /// Start no provider process and make no request.
        #[arg(long)]
        cached: bool,
        #[command(flatten)]
        options: Options,
    },
    /// Answer snapshot requests in JSON Lines on standard input and output.
    ///
    /// For other programs: a consumer starts this as a child process. The
    /// first line is a hello, which needs no collection. Each request
    /// line {"id":1,"type":"get","usage":"cached"} is answered by one
    /// snapshot line from a pass that starts after it was read, or by an
    /// error line. "usage":"live" permits the account queries that are due
    /// (each home at most once a minute while its sign-in stays the same, at
    /// once when its sign-in changes), unless the configuration turns
    /// live usage off. One request is served and one may wait; a further one
    /// is answered "busy". The end of input or {"type":"end"} ends it with
    /// exit code 0 within a quarter second once read, and so does output
    /// that is closed or not read for 10 seconds. Passive: no action ever
    /// runs from it. Lines and rules: docs/json-schema.md.
    Query {
        #[command(flatten)]
        options: Options,
    },
    /// Print a snapshot line in JSON Lines at an interval.
    ///
    /// The same lines as `ttam query`: a hello, then one snapshot line per
    /// pass. --interval is the least time between the starts of two passes:
    /// after a pass or a write that took longer, the next starts at once.
    /// Reads nothing on standard input, and ends when its output is closed
    /// or not read for 10 seconds. Account usage is queried live only with
    /// --live-usage, or with `[usage] live = true` unless --no-live-usage is
    /// given. Passive: no action ever runs from it.
    Stream {
        #[command(flatten)]
        options: Options,
    },
    /// Show the live view in a browser on this machine.
    ///
    /// Serves one page on 127.0.0.1 and prints a link to it with a token
    /// made for this run: only a page that has the token gets data. The page
    /// shows every pane of the live view and the details of the session you
    /// choose. The page can end a session's process after confirmation, as
    /// x does in the live view, so whoever holds the link can end sessions,
    /// also without the page's dialog. It cannot change a setting or ask for
    /// a usage refresh. A pass runs only while an open page asks, at
    /// --interval, and account usage is queried as in the terminal view.
    /// Ctrl-C stops it. Runs on Linux, macOS and Windows; on Windows it does
    /// not run elevated, except with --demo, whose page ends nothing.
    Web {
        #[command(flatten)]
        options: Options,
    },
}
impl Command {
    fn take_options(&mut self) -> Options {
        match self {
            Self::Doctor { options }
            | Self::Explain { options, .. }
            | Self::Kill { options, .. }
            | Self::Usage { options, .. }
            | Self::Query { options }
            | Self::Stream { options }
            | Self::Web { options, .. } => std::mem::take(options),
        }
    }
}
fn main() {
    let (code, report) = status(&run());
    if let Some(report) = report {
        let _ = writeln!(io::stderr(), "{report}");
    }
    if code != 0 {
        std::process::exit(code);
    }
}

/// The exit code of `result`, and the line that reports its error.
fn status(result: &Result<()>) -> (i32, Option<String>) {
    match result {
        Err(error)
            if !error
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe) =>
        {
            (1, Some(format!("ttam: {error:#}")))
        }
        _ => (0, None),
    }
}
fn run() -> Result<()> {
    let (command, cli) = parse(std::env::args_os()).unwrap_or_else(|error| error.exit());
    let demo_interval = ttam_core::settings::interval(cli.interval.unwrap_or(1.0))?;
    let explain = match &command {
        Some(Command::Explain { id, .. }) => Some(id.clone()),
        _ => None,
    };
    let report = match &explain {
        Some(filter) => Report::Explain {
            filter: filter.clone(),
            json: cli.json,
        },
        None if cli.json => Report::Json,
        None if matches!(command, Some(Command::Doctor { .. })) => Report::Doctor,
        None => Report::Text,
    };
    if let Some(Command::Kill { id, force, yes, .. }) = &command {
        return kill(&cli, id, *force, *yes);
    }
    if let Some(Command::Usage { cached, .. }) = &command {
        return usage(&cli, *cached);
    }
    if let Some(Command::Query { .. } | Command::Stream { .. }) = &command {
        let query = matches!(command, Some(Command::Query { .. }));
        let mut settings = configured(&cli)?.settings;
        // A consumer of `query` permits live usage per request; `stream`
        // queries only when asked, as the one-shot modes do.
        settings.live_usage = Some(settings.live_usage_for(query));
        // Each exits the process itself at the end.
        match if query {
            ttam_core::machine::query(settings, "ttam")?
        } else {
            ttam_core::machine::stream(settings)?
        } {}
    }
    if let Some(Command::Web { .. }) = &command {
        let config = if cli.demo {
            Config::unsaved(ttam_core::demo::config(demo_interval))
        } else {
            let mut config = configured(&cli)?;
            config.settings.live_usage = Some(config.settings.live_usage_for(true));
            config
        };
        // It exits the process itself at the end.
        match ttam::web::run(config, cli.demo)? {}
    }
    if cli.demo && (cli.once || cli.json || !io::stdout().is_terminal() || command.is_some()) {
        return ttam::once::print(&demo::snapshot(), &report, &mut io::stdout());
    }
    if cli.once || cli.json || command.is_some() || !io::stdout().is_terminal() {
        return ttam::once::snapshot(
            &Watch::new(),
            || configured(&cli),
            report,
            &mut io::stdout(),
        );
    }
    let mut config = if cli.demo {
        Config::unsaved(ttam_core::demo::config(demo_interval))
    } else {
        configured(&cli)?
    };
    if let Some(theme) = &cli.theme {
        config.theme = theme.clone();
    }
    config.settings.live_usage = Some(!cli.demo && config.settings.live_usage_for(true));
    let watch = Watch::new();
    let refresh_usage = Arc::new(AtomicBool::new(false));
    let usage_drawn = Arc::new(AtomicBool::new(true));
    let options = UiOptions {
        interval: config.settings.interval,
        plain: cli.plain,
        layout: config.layout.clone(),
        theme: config.theme.clone(),
        bell: config.bell,
        live_usage: ui::LiveUsage::of(&config, cli.demo),
        refresh_usage: refresh_usage.clone(),
        usage_drawn: usage_drawn.clone(),
        settings: ui::SettingsSource::of(&config),
        demo: cli.demo,
        watch: Arc::clone(&watch),
    };
    let shared = LatestSnapshot::new(if cli.demo {
        demo::snapshot()
    } else {
        Snapshot::empty()
    });
    let stop = Arc::new(AtomicBool::new(false));
    #[cfg(unix)]
    for signal in [
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGHUP,
    ] {
        signal_hook::flag::register(signal, stop.clone())?;
    }
    #[cfg(windows)]
    stop_at_ctrl_break(&stop);
    let worker = if cli.demo {
        let shared = shared.clone();
        let stop = stop.clone();
        let interval = config.settings.interval;
        std::thread::spawn(move || {
            let mut start = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                let left = interval.saturating_sub(start.elapsed());
                if !left.is_zero() {
                    std::thread::sleep(left.min(Duration::from_millis(100)));
                    continue;
                }
                start = Instant::now();
                let updated = shared.current().and_then(|snapshot| {
                    shared.publish(demo::next_at(&snapshot, ttam_core::model::now_ms()))
                });
                if updated.is_err() {
                    return;
                }
            }
        })
    } else {
        start_worker(
            config.settings,
            shared.clone(),
            stop.clone(),
            refresh_usage,
            usage_drawn,
            watch,
        )
    };
    let outcome = panic::catch_unwind(AssertUnwindSafe(|| ui::run(shared, stop.clone(), options)));
    finish(outcome, worker, &stop)
}

/// Let Ctrl+Break set `stop`, as the signals do on Linux and macOS. Windows
/// takes it for itself in raw mode too, and ends the process there and then.
/// It still does so for a second one, when the view does not react.
#[cfg(windows)]
fn stop_at_ctrl_break(stop: &Arc<AtomicBool>) {
    use std::sync::OnceLock;
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, SetConsoleCtrlHandler};

    static STOP: OnceLock<Arc<AtomicBool>> = OnceLock::new();
    /// Whether it takes the event from Windows.
    unsafe extern "system" fn handler(event: u32) -> i32 {
        let first = || {
            STOP.get()
                .is_some_and(|stop| !stop.swap(true, Ordering::AcqRel))
        };
        (event == CTRL_BREAK_EVENT && first()).into()
    }
    STOP.get_or_init(|| stop.clone());
    // SAFETY: the handler is a function, and what it uses lives as long as
    // the process.
    unsafe { SetConsoleCtrlHandler(Some(handler), 1) };
}

/// How long the end of the live view waits for the collection pass in
/// progress. A pass checks the stop between its steps, and one step, an
/// ownership question on a loaded Windows machine, took over two seconds.
/// Waiting lets the collector end its account queries itself; a pass stuck
/// in a call that never returns, on a hung network share for example, is
/// not waited for longer.
const QUIT_WAIT: Duration = Duration::from_secs(3);

/// What a panic that unwinds out of `main` exits with.
const PANIC_EXIT: i32 = 101;

/// How long the exit past a stuck pass gives its error line: standard
/// error may be a pipe that takes no more.
const REPORT_WAIT: Duration = Duration::from_millis(250);

/// End the live view with `outcome`, after the worker stopped. When it does
/// not stop within [`QUIT_WAIT`], the process exits with the code `outcome`
/// would give, ending the account query processes, which the collector of
/// the stuck pass cannot.
fn finish(
    outcome: std::thread::Result<Result<()>>,
    worker: JoinHandle<()>,
    stop: &AtomicBool,
) -> Result<()> {
    stop.store(true, Ordering::Relaxed);
    let deadline = Instant::now() + QUIT_WAIT;
    while !worker.is_finished() {
        if Instant::now() >= deadline {
            let (code, report) = match &outcome {
                Ok(result) => status(result),
                Err(_) => (PANIC_EXIT, None),
            };
            if let Some(report) = report {
                let said = std::thread::spawn(move || {
                    let _ = writeln!(io::stderr(), "{report}");
                });
                let until = Instant::now() + REPORT_WAIT;
                while !said.is_finished() && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            ttam_core::live_usage::exit(code);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = worker.join();
    outcome.unwrap_or_else(|payload| panic::resume_unwind(payload))
}

/// The configuration with the command-line options that override it.
fn configured(cli: &Options) -> Result<Config> {
    let mut config = Config::load(cli.config.as_deref(), &cli.given, cli.interval)?;
    if cli.live_usage {
        config.settings.live_usage = Some(true);
    }
    if cli.no_live_usage {
        config.settings.live_usage = Some(false);
    }
    if cli.no_usage_requests {
        config.settings.no_requests();
    }
    if cli.no_usage_programs {
        config.settings.no_programs();
    }
    if cli.keychain || cli.no_keychain {
        config.settings.keychain = cli.keychain;
    }
    Ok(config)
}

/// `ttam usage`: read the accounts, print them, and exit with
/// [`ttam_core::usage::EXIT_NO_READING`] when the report is not complete.
fn usage(cli: &Options, cached: bool) -> Result<()> {
    if cached && cli.live_usage {
        anyhow::bail!("--cached starts no account query; it contradicts --live-usage");
    }
    if cli.demo {
        let demo = demo::snapshot();
        let report = ttam_core::usage::UsageReport::new(
            demo.homes,
            demo.account_usage,
            demo.diagnostics,
            demo.captured_at_ms,
        );
        return ttam::once::print_usage(&report, cli.json, &mut io::stdout());
    }
    ttam::once::usage(
        &Watch::new(),
        || configured(cli),
        cached,
        cli.json,
        &mut io::stdout(),
    )
}

/// `ttam kill`: refuse early when nothing may act, resolve against a fresh
/// collection, confirm, then act. Exits non-zero unless the process was
/// stopped.
fn kill(cli: &Options, id: &str, force: bool, yes: bool) -> Result<()> {
    // The facts and the question go to standard error, which a person must
    // see too; standard output carries only the result.
    let interactive = io::stdin().is_terminal() && io::stderr().is_terminal();
    if !yes && !interactive {
        anyhow::bail!(
            "input or standard error is not a terminal, so kill cannot ask for confirmation. Pass --yes to confirm. Nothing was killed."
        );
    }
    // Collection that stands still gives up before anything is ended. The
    // question waits for a person, outside collection, and the result is
    // written after the act, outside it too.
    ttam_core::watch::one_shot(&Watch::new(), GIVE_UP, || {
        let (mut collector, lineage, target) = collecting(|| -> Result<_> {
            let mut settings =
                Config::load(cli.config.as_deref(), &cli.given, cli.interval)?.settings;
            // Resolution needs processes and sessions, not account usage.
            settings.live_usage = Some(false);
            let Some(lineage) = ttam_core::platform::monitor_lineage() else {
                anyhow::bail!("this monitor's ancestors could not be read. Nothing was killed.");
            };
            let mut collector = Collector::new(settings, Admission::AtOnce);
            // A cold first cycle can miss workflow members. The second sees
            // them, as the live view does, so "Also ends" counts them.
            collector.collect();
            let snapshot = collector.collect();
            let target = ttam_core::kill::resolve(&snapshot, id, &lineage).map_err(|refusal| {
                anyhow::anyhow!("cannot kill {id:?}: {refusal}. Nothing was killed.")
            })?;
            Ok((collector, lineage, target))
        })?;
        let stop = if force || !ttam_core::platform::GRACEFUL_STOP {
            ttam_core::platform::Stop::Forced
        } else {
            ttam_core::platform::Stop::Graceful
        };
        let stopped = ttam::confirm::on_terminal(
            &target,
            stop,
            yes,
            interactive,
            |offered| {
                collecting(|| {
                    ttam_core::kill::still_stands(offered, &collector.collect(), &lineage)
                })
            },
            ttam_core::kill::execute,
        )
        // Not an io::Error any more: main() exits 0 on a broken pipe, and a
        // kill whose output could not be written must not report success.
        .map_err(|error| anyhow::anyhow!("could not write kill output: {error}"))?;
        if !stopped {
            std::process::exit(1);
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn options(args: &[&str]) -> Result<Options, String> {
        parse(std::iter::once("ttam").chain(args.iter().copied()))
            .map(|(_, options)| options)
            .map_err(|error| error.to_string())
    }

    #[test]
    fn options_on_both_sides_of_the_subcommand_count_once_each() {
        let both = options(&[
            "--home",
            "claude:a=/a",
            "--binary",
            "claude=/c",
            "usage",
            "--home",
            "codex:b=/b",
            "--binary",
            "codex=/x",
        ])
        .unwrap();
        let homes: Vec<&str> = both.home.iter().map(|h| h.label.as_str()).collect();
        assert_eq!(homes, ["a", "b"]);
        let binaries: Vec<_> = both.binary.iter().map(|b| b.provider).collect();
        assert_eq!(
            binaries,
            [
                ttam_core::model::Provider::Claude,
                ttam_core::model::Provider::Codex
            ]
        );
        let split = options(&["-i", "2", "--no-keychain", "web", "--demo"]).unwrap();
        assert_eq!(split.interval, Some(2.0));
        assert!(split.no_keychain && split.demo);
        for (args, error) in [
            (
                &["--once", "doctor", "--once"][..],
                "'--once' cannot be used multiple times",
            ),
            (
                &["-i", "2", "doctor", "-i", "3"],
                "'--interval <SECONDS>' cannot be used multiple times",
            ),
            (
                &["--config", "a", "usage", "--config", "b"],
                "'--config <FILE>' cannot be used multiple times",
            ),
            (
                &["--theme", "dark", "usage", "--theme", "ansi"],
                "'--theme <THEME>' cannot be used multiple times",
            ),
            (
                &["--json", "explain", "--once"],
                "'--json' cannot be used with '--once'",
            ),
            (
                &["--json", "--once"],
                "'--json' cannot be used with '--once'",
            ),
            (
                &["--demo", "usage", "--live-usage"],
                "'--live-usage' cannot be used with '--demo'",
            ),
            (
                &["--demo", "--config", "a"],
                "'--config' cannot be used with '--demo'",
            ),
            (
                &["--home", "claude:a=/a", "web", "--demo"],
                "'--home' cannot be used with '--demo'",
            ),
            (
                &["usage", "--demo", "--binary", "codex=/x"],
                "'--binary' cannot be used with '--demo'",
            ),
            (
                &["--no-live-usage", "explain", "--live-usage"],
                "'--live-usage' cannot be used with '--no-live-usage'",
            ),
        ] {
            let message = options(args).err().unwrap_or_default();
            assert!(message.contains(error), "{args:?}: {message}");
        }
    }

    /// The help of a command lists the options that it uses, and the command
    /// refuses the others, on either side of its name.
    #[test]
    fn a_command_lists_the_options_it_uses_and_refuses_the_others() {
        let usage = "--live-usage --no-live-usage --no-usage-requests --no-usage-programs \
                     --keychain --no-keychain --binary";
        for (command, used) in [
            (&["doctor"][..], format!("--json --demo {usage}")),
            (&["explain"], format!("--json {usage}")),
            (&["kill", "x"], "--force --yes".into()),
            (&["kill", "x", "--yes"], "--force --yes".into()),
            (&["usage"], format!("--cached --json --demo {usage}")),
            (&["query"], usage.into()),
            (&["stream"], format!("--interval {usage}")),
            (&["web"], format!("--demo --interval {usage}")),
        ] {
            let name = command[0];
            let used = format!("--config --home --help {used}");
            let used: BTreeSet<&str> = used.split_whitespace().collect();
            let mut line = command_line();
            let help = line.find_subcommand_mut(name).unwrap().render_help();
            let help = help.to_string();
            let listed = help
                .lines()
                .filter(|line| line.trim_start().starts_with('-'))
                .filter_map(|line| line.split_whitespace().find(|word| word.starts_with("--")));
            assert_eq!(listed.collect::<BTreeSet<_>>(), used, "{help}");
            for given in [
                "--once",
                "--json",
                "--plain",
                "--demo",
                "--interval=2",
                "--config=a",
                "--home=claude:a=/a",
                "--live-usage",
                "--no-live-usage",
                "--no-usage-requests",
                "--no-usage-programs",
                "--keychain",
                "--no-keychain",
                "--binary=codex=/x",
                "--theme=dark",
            ] {
                let option = given.split('=').next().unwrap();
                let refusal = format!("'{option}' cannot be used with 'ttam {name}'");
                for args in [[&[given], command].concat(), [command, &[given]].concat()] {
                    let error = options(&args).err().unwrap_or_default();
                    let as_listed = if used.contains(option) {
                        error.is_empty()
                    } else {
                        error.contains(&refusal)
                    };
                    assert!(as_listed, "{args:?}: {error}");
                }
            }
        }
    }

    /// At 80 columns the short help says each option in one line, under a
    /// heading of what it is for.
    #[test]
    fn the_short_help_has_a_line_for_each_option() {
        let line = command_line();
        let help = line.clone().term_width(80).render_help().to_string();
        for (heading, option) in [
            (OUTPUT, "--once"),
            (HOMES, "--home <ID:LABEL=PATH>"),
            (USAGE, "--live-usage"),
        ] {
            let (_, part) = help.split_once(&format!("\n{heading}:\n")).unwrap();
            let part = part.split("\n\n").next().unwrap();
            assert!(part.contains(option), "{heading}: {help}");
        }
        for command in std::iter::once(&line).chain(line.get_subcommands()) {
            let help = command.clone().term_width(80).render_help().to_string();
            let (_, options) = help.split_once("\nOptions:\n").unwrap();
            for line in options.lines().filter(|line| line.starts_with(' ')) {
                assert!(line.trim_start().starts_with('-'), "{help}");
            }
        }
    }

    /// `prefix` and a code unit no UTF-8 string holds.
    fn not_utf8(prefix: &str) -> std::ffi::OsString {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let mut bytes = prefix.as_bytes().to_vec();
            bytes.push(0xff);
            std::ffi::OsString::from_vec(bytes)
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;
            let mut wide: Vec<u16> = prefix.encode_utf16().collect();
            wide.push(0xd800);
            std::ffi::OsString::from_wide(&wide)
        }
    }

    /// The Cursor CLI has one home, so none is added for it.
    #[test]
    fn the_help_names_the_apps_that_take_a_home() {
        let help = home_help();
        for provider in ttam_core::model::Provider::ALL {
            let id = provider.id();
            let taken = options(&["--home", &format!("{id}:work=/w")]).is_ok();
            assert_eq!(help.contains(&format!(" {id}")), taken, "{id}: {help}");
        }
    }

    #[test]
    fn home_and_binary_paths_need_not_be_utf8() {
        let home_path = not_utf8("/srv/home-");
        let binary_path = not_utf8("/opt/codex-");
        let mut home = std::ffi::OsString::from("codex:odd=");
        home.push(&home_path);
        let mut binary = std::ffi::OsString::from("codex=");
        binary.push(&binary_path);
        let (_, options) = parse([
            "ttam".into(),
            "--home".into(),
            home,
            "usage".into(),
            "--binary".into(),
            binary,
        ])
        .unwrap();
        assert_eq!(options.home[0].label, "odd");
        assert_eq!(options.home[0].path.as_os_str(), home_path);
        assert_eq!(options.binary[0].path.as_os_str(), binary_path);
    }

    /// A worker that stops in time is joined before the view's outcome, a
    /// panic included, goes on: the collector has ended its queries itself.
    #[test]
    fn a_worker_that_stops_is_joined_before_the_outcome_goes_on() {
        let stop = Arc::new(AtomicBool::new(false));
        let cleaned = Arc::new(AtomicBool::new(false));
        let worker = {
            let (stop, cleaned) = (stop.clone(), cleaned.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                cleaned.store(true, Ordering::Relaxed);
            })
        };
        let outcome = panic::catch_unwind(|| -> Result<()> { panic!("synthetic UI failure") });
        let result = panic::catch_unwind(AssertUnwindSafe(|| finish(outcome, worker, &stop)));
        assert!(result.is_err());
        assert!(cleaned.load(Ordering::Relaxed));
    }

    /// The end of the live view, whichever way it came, ends the process
    /// within [`QUIT_WAIT`] and a margin while the worker never stops, with
    /// the code that end gives. Each end runs in a child test, as the exit
    /// ends the account query processes of the whole process.
    #[test]
    fn the_end_of_the_view_exits_in_time_while_the_worker_never_stops() {
        let started = Instant::now();
        let ends = [
            ("ok", 0, None),
            ("error", 1, Some("ttam: synthetic view error")),
            ("broken-pipe", 0, None),
            ("panic", PANIC_EXIT, Some("synthetic UI failure")),
        ];
        let mut children: Vec<_> = ends
            .into_iter()
            .map(|(end, code, said)| {
                let child = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "tests::ends_with_a_worker_that_never_stops",
                        "--ignored",
                        "--nocapture",
                    ])
                    .env("TTAM_TEST_VIEW_END", end)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .unwrap();
                (end, code, said, child)
            })
            .collect();
        let deadline = started + QUIT_WAIT + Duration::from_secs(5);
        while children
            .iter_mut()
            .any(|(_, _, _, child)| child.try_wait().unwrap().is_none())
        {
            if Instant::now() >= deadline {
                for (_, _, _, child) in &mut children {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                panic!("the process did not exit in time");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        for (end, code, said, child) in children {
            let output = child.wait_with_output().unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(code), "{end}: {stderr}");
            // Each end says what it has to say once, and nothing of another.
            for (_, _, line) in ends {
                let Some(line) = line else { continue };
                assert_eq!(
                    stderr.matches(line).count(),
                    usize::from(said == Some(line)),
                    "{end}: {stderr}"
                );
            }
        }
    }

    #[test]
    #[ignore = "a child of the_end_of_the_view_exits_in_time_while_the_worker_never_stops"]
    fn ends_with_a_worker_that_never_stops() {
        let Ok(end) = std::env::var("TTAM_TEST_VIEW_END") else {
            return;
        };
        let worker = std::thread::spawn(|| {
            loop {
                std::thread::park();
            }
        });
        let outcome = match end.as_str() {
            "ok" => Ok(Ok(())),
            "error" => Ok(Err(anyhow::anyhow!("synthetic view error"))),
            "broken-pipe" => Ok(Err(io::Error::from(io::ErrorKind::BrokenPipe).into())),
            // A real panic, which the panic hook reports as it unwinds.
            _ => panic::catch_unwind(|| -> Result<()> { panic!("synthetic UI failure") }),
        };
        let _ = finish(outcome, worker, &AtomicBool::new(false));
        // No end's own code: `finish` came back.
        std::process::exit(99);
    }
}
