//! `ttam-core`: the core of TTAM as a program that another app starts by
//! path and talks JSON Lines with, as with `ttam query`. Its settings are
//! its arguments: it reads no settings file and writes no file, and it has
//! no code path that ends a process.

use clap_lex::RawArgs;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use ttam_core::model::Provider;
use ttam_core::providers::{joined, joined_where};
use ttam_core::settings::{BinaryArg, Env, Given, HomeArg, LiveQuery, Settings, Written};

/// What a command line asks for.
enum Asked {
    Query(Query),
    Help,
    Version,
}

/// The arguments of `query`.
#[derive(Default)]
struct Query {
    given: Given,
    live_usage: bool,
    keychain: bool,
    no_usage: Vec<Provider>,
    no_requests: bool,
    no_programs: bool,
}

impl Query {
    /// The settings of these arguments alone, with the homes found in the
    /// environment.
    fn settings(self) -> anyhow::Result<Settings> {
        let mut written = Written {
            live_usage: Some(self.live_usage),
            keychain: Some(self.keychain),
            requests: Some(!self.no_requests),
            programs: Some(!self.no_programs),
            ..Written::default()
        };
        for provider in self.no_usage {
            written.providers[provider].usage = Some(false);
        }
        Settings::resolve(written, &self.given, None, &Env::current()?)
    }
}

fn parse(args: impl IntoIterator<Item = impl Into<OsString>>) -> Result<Asked, String> {
    let raw = RawArgs::new(args);
    let mut cursor = raw.cursor();
    raw.next(&mut cursor);
    let mut command = false;
    let mut query = Query::default();
    let (mut homes, mut binaries) = (Vec::new(), Vec::new());
    while let Some(arg) = raw.next(&mut cursor) {
        let shown = arg.display().to_string();
        if !arg.is_long() {
            match arg.to_value_os().to_str() {
                Some("-h") => return Ok(Asked::Help),
                Some("-V") => return Ok(Asked::Version),
                Some("query") if !command => command = true,
                _ => return Err(format!("unexpected argument '{shown}'")),
            }
            continue;
        }
        let Some((Ok(name), attached)) = arg.to_long() else {
            return Err(format!("unexpected argument '{shown}'"));
        };
        let bare = || match attached {
            Some(_) => Err(format!("--{name} takes no value")),
            None => Ok(true),
        };
        let mut value = || -> Result<&OsStr, String> {
            attached
                .or_else(|| raw.next_os(&mut cursor))
                .ok_or_else(|| format!("--{name} needs a value"))
        };
        let refused = |error: anyhow::Error| error.to_string();
        match name {
            "help" if bare()? => return Ok(Asked::Help),
            "version" if bare()? => return Ok(Asked::Version),
            "live-usage" => query.live_usage = bare()?,
            "keychain" => query.keychain = bare()?,
            "no-usage-requests" => query.no_requests = bare()?,
            "no-usage-programs" => query.no_programs = bare()?,
            "home" => homes.push(HomeArg::parse(value()?).map_err(refused)?),
            "binary" => binaries.push(BinaryArg::parse(value()?).map_err(refused)?),
            "no-usage" => {
                let id = value()?.to_string_lossy();
                let provider = Provider::from_id(&id).ok_or_else(|| {
                    format!(
                        "unknown provider {id:?} in --no-usage; the providers are {}",
                        joined(|spec| spec.id, "and")
                    )
                })?;
                query.no_usage.push(provider);
            }
            _ => return Err(format!("unexpected argument '{shown}'")),
        }
    }
    if !command {
        return Err("the command is missing: ttam-core query".into());
    }
    query.given = Given::new(homes, binaries).map_err(|error| error.to_string())?;
    Ok(Asked::Query(query))
}

fn help() -> String {
    let homes = joined_where(|p| p.spec().takes_homes(), |spec| spec.id, "or");
    let binaries = joined_where(|p| p.spec().executable.is_some(), |spec| spec.id, "or");
    // What one kind of route alone asks, which turning it off leaves unasked.
    let requests = joined_where(
        |p| {
            let request = LiveQuery {
                programs: false,
                ..LiveQuery::default()
            };
            p != Provider::Claude && request.asks(p)
        },
        |spec| spec.label,
        "and",
    );
    let programs = joined_where(
        |p| {
            let program = LiveQuery {
                requests: false,
                ..LiveQuery::default()
            };
            p != Provider::Claude && program.asks(p)
        },
        |spec| spec.label,
        "and",
    );
    format!(
        "ttam-core {version}: the core of TTAM, for an app that embeds it

Usage: ttam-core query [OPTIONS]

Answers snapshot requests in JSON Lines on standard input and output, as
`ttam query` does: the same lines, the same rules. Its settings are its
arguments: it reads no settings file, writes no file and ends no process.
Without --live-usage it starts no provider program, sends nothing and uses
no sign-in token: a request for live usage is answered from what the
providers cached.

Options:
  --home ID:LABEL=PATH  Add a home to the ones found, with ID {homes}.
                        Repeat for more.
  --binary ID=PATH      The executable a provider's usage query runs, when
                        not the one found on PATH, with ID {binaries}.
                        Once per provider.
  --live-usage          Ask the providers for account usage when a request
                        says \"usage\":\"live\".
  --keychain            On macOS, let usage queries read the sign-ins kept
                        in the login keychain. Off without it.
  --no-usage ID         Never ask this provider for account usage. Repeat
                        for more.
  --no-usage-requests   Make no request of TTAM's own with a saved sign-in:
                        Claude is then asked by Claude Code alone, and
                        {requests} not at all.
  --no-usage-programs   Start no provider program, to ask usage or to renew
                        a sign-in: Claude is then asked by request alone,
                        and {programs} not at all.
  -h, --help            Print this help.
  -V, --version         Print the version.
",
        version = env!("CARGO_PKG_VERSION"),
    )
}

/// Print `text` and exit with `code`: on standard output for 0, else as
/// one line on standard error.
fn exit(code: i32, text: &str) -> ! {
    let _ = if code == 0 {
        write!(std::io::stdout(), "{text}")
    } else {
        writeln!(std::io::stderr(), "ttam-core: {text}")
    };
    std::process::exit(code)
}

fn main() {
    let query = match parse(std::env::args_os()) {
        Ok(Asked::Query(query)) => query,
        Ok(Asked::Help) => exit(0, &help()),
        Ok(Asked::Version) => exit(0, &format!("ttam-core {}\n", env!("CARGO_PKG_VERSION"))),
        Err(message) => exit(2, &message),
    };
    let error = match query.settings() {
        Ok(settings) => match ttam_core::machine::query(settings, "ttam-core") {
            Err(error) => anyhow::Error::from(error),
        },
        Err(error) => error,
    };
    exit(1, &format!("{error:#}"))
}
