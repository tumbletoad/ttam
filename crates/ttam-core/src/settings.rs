//! The settings collection reads, and how they are made from what the
//! command line gave and what a settings file holds, already parsed.

use crate::model::{Diagnostic, Home, PerProvider, Provider};
use anyhow::{Context, Result, bail};
use clap_lex::OsStrExt;
use std::{
    collections::{BTreeMap, HashSet},
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Debug, Clone)]
pub struct Settings {
    pub homes: PerProvider<Vec<Home>>,
    pub interval: Duration,
    pub diagnostics: Vec<Diagnostic>,
    /// Live account queries. `None` means not configured: on in the live
    /// view, off in one-shot modes. Resolved before a collector is built.
    /// The master switch over every provider's own.
    pub live_usage: Option<bool>,
    /// Live queries read the sign-ins that Claude Code, Antigravity and the
    /// Cursor CLI keep in the macOS keychain. Off unless the program that
    /// hosts the core turns it on; no effect on other systems.
    pub keychain: bool,
    /// `requests` in `[usage]`, or its flag: off, no provider is asked by
    /// TTAM's own request. Each provider's [`LiveQuery`] holds it too.
    pub requests: bool,
    /// `programs` in `[usage]`, or its flag: off, no provider's program is
    /// started. Each provider's [`LiveQuery`] holds it too.
    pub programs: bool,
    pub queries: PerProvider<LiveQuery>,
}

/// A provider's live usage queries: `usage` and `binary` in its table, and
/// the kinds of route that may ask it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveQuery {
    /// Off: the provider's homes are never queried, whatever
    /// [`Settings::live_usage`] says.
    pub enabled: bool,
    /// The executable a query runs, when not found on `PATH`.
    pub binary: Option<PathBuf>,
    /// TTAM may ask the provider's service itself, with a home's saved
    /// sign-in: off by `requests` in `[usage]`, and for Claude in its table.
    /// Off for Claude, no Claude sign-in is read.
    pub requests: bool,
    /// TTAM may start the provider's program, to ask its usage or to renew a
    /// sign-in: off by `programs` in `[usage]`, and for Claude in its table.
    pub programs: bool,
}

impl Default for LiveQuery {
    fn default() -> Self {
        Self {
            enabled: true,
            binary: None,
            requests: true,
            programs: true,
        }
    }
}

impl LiveQuery {
    /// Whether `provider`, whose query this is, is asked at all: its usage
    /// is on, and so is a kind of route that asks it.
    pub fn asks(&self, provider: Provider) -> bool {
        self.enabled
            && match provider {
                Provider::Claude => self.requests || self.programs,
                Provider::Codex => self.programs,
                Provider::Antigravity | Provider::Cursor | Provider::Grok => self.requests,
            }
    }
}

/// Every provider queried, with these executables.
#[cfg(test)]
pub(crate) fn queries_with(binaries: PerProvider<Option<PathBuf>>) -> PerProvider<LiveQuery> {
    binaries.map(|_, binary| LiveQuery {
        binary,
        ..LiveQuery::default()
    })
}

/// The smallest and largest accepted collection interval in seconds.
pub const INTERVAL_SECONDS: std::ops::RangeInclusive<f64> = 0.25..=60.0;
/// The collection interval when none is configured.
pub fn default_interval_seconds() -> f64 {
    if cfg!(windows) { 3.0 } else { 1.0 }
}

pub fn user_home() -> Result<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .context("Cannot find your home directory; set HOME or USERPROFILE")
}
pub fn interval(seconds: f64) -> Result<Duration> {
    if !seconds.is_finite() || !INTERVAL_SECONDS.contains(&seconds) {
        bail!("interval must be between 0.25 and 60 seconds");
    }
    Ok(Duration::from_secs_f64(seconds))
}
/// `path` with a leading `~` replaced by the user's home.
fn expand_tilde(path: &Path, home: &Path) -> PathBuf {
    match path.strip_prefix("~") {
        Ok(rest) if rest.as_os_str().is_empty() => home.to_path_buf(),
        Ok(rest) => home.join(rest),
        Err(_) => path.to_path_buf(),
    }
}
pub fn expand_path(path: &Path, home: &Path) -> Result<PathBuf> {
    let expanded = expand_tilde(path, home);
    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()?.join(expanded)
    };
    // A home or a binary on a share is not the configuration file.
    Ok(crate::homes::canonical(absolute))
}
/// The provider an option value names by its ID.
fn provider_named(id: &str, option: &str) -> Result<Provider> {
    Provider::from_id(id).with_context(|| {
        format!(
            "unknown provider {id:?} in {option}; the providers are {}",
            crate::providers::joined(|spec| spec.id, "and")
        )
    })
}

/// A `--home` value, `ID:LABEL=PATH`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HomeArg {
    pub provider: Provider,
    pub label: String,
    pub path: PathBuf,
}

impl HomeArg {
    /// The path stays an OS string: a native path need not be UTF-8.
    pub fn parse(value: &OsStr) -> Result<Self> {
        // A Windows path holds a colon too, so the ID is what comes before
        // the first one, and it holds no `=`.
        let Some((id, label, path)) = value
            .split_once(":")
            .and_then(|(id, rest)| Some((id.to_str()?, rest)))
            .filter(|(id, _)| !id.contains('='))
            .and_then(|(id, rest)| Some((id, rest.split_once("=")?)))
            .map(|(id, (label, path))| (id, label, path))
        else {
            bail!("use --home ID:LABEL=PATH, for example --home claude:work=/srv/claude-work");
        };
        let provider = provider_named(id, "--home")?;
        takes_homes(provider, "--home")?;
        // A label that is not UTF-8 is not ASCII either: the check refuses
        // it as empty.
        let label = label.to_str().unwrap_or_default();
        let path = PathBuf::from(path);
        check_home(provider, label, &path)?;
        Ok(Self {
            provider,
            label: label.to_owned(),
            path,
        })
    }
}

/// A `--binary` value, `ID=PATH`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BinaryArg {
    pub provider: Provider,
    pub path: PathBuf,
}

impl BinaryArg {
    /// The path stays an OS string: a native path need not be UTF-8.
    pub fn parse(value: &OsStr) -> Result<Self> {
        let Some((id, path)) = value.split_once("=") else {
            bail!("use --binary ID=PATH, for example --binary codex=/opt/codex/bin/codex");
        };
        let provider = provider_named(&id.to_string_lossy(), "--binary")?;
        takes_binary(provider, "--binary")?;
        if path.is_empty() {
            bail!("the {} executable path is empty", provider.spec().product);
        }
        Ok(Self {
            provider,
            path: PathBuf::from(path),
        })
    }
}

/// The `--home` and `--binary` values of one command line, refused as far
/// as the command line alone can tell: a home label, or a provider's
/// executable, given twice, and more homes of a provider than are read.
#[derive(Clone, Debug, Default)]
pub struct Given {
    homes: Vec<HomeArg>,
    binaries: Vec<BinaryArg>,
}

impl Given {
    pub fn new(homes: Vec<HomeArg>, binaries: Vec<BinaryArg>) -> Result<Self> {
        for provider in Provider::ALL {
            let mut labels: Vec<&str> = Vec::new();
            for arg in homes.iter().filter(|arg| arg.provider == provider) {
                let key = provider.label_key(&arg.label);
                if let Some(other) = labels.iter().find(|old| provider.label_key(old) == key) {
                    return Err(one_account(provider, other, &arg.label));
                }
                labels.push(&arg.label);
            }
            if labels.len() > crate::homes::HOMES_MAX {
                bail!(
                    "At most {} {} homes may be configured",
                    crate::homes::HOMES_MAX,
                    provider.label()
                );
            }
        }
        let mut named = HashSet::new();
        for arg in &binaries {
            if !named.insert(arg.provider) {
                bail!("--binary names {} more than once", arg.provider.id());
            }
        }
        Ok(Self { homes, binaries })
    }
}

/// The part of a settings file that collection reads, as written there.
#[derive(Debug, Default)]
pub struct Written {
    pub interval_seconds: Option<f64>,
    /// `[usage] live`.
    pub live_usage: Option<bool>,
    /// `[usage] keychain`.
    pub keychain: Option<bool>,
    /// `[usage] requests`.
    pub requests: Option<bool>,
    /// `[usage] programs`.
    pub programs: Option<bool>,
    pub providers: PerProvider<ProviderTable>,
}

/// A provider's table, `[<id>]`, as written.
#[derive(Debug, Default)]
pub struct ProviderTable {
    /// Homes to add to the ones found, label = path.
    pub homes: BTreeMap<String, PathBuf>,
    pub binary: Option<PathBuf>,
    pub usage: Option<bool>,
    /// Claude's alone, as every other provider is asked one way, which
    /// `usage` turns off.
    pub requests: Option<bool>,
    pub programs: Option<bool>,
}

impl ProviderTable {
    /// Refuse what [`Settings::resolve`] refuses in `provider`'s table
    /// without looking at the machine.
    pub fn check(&self, provider: Provider) -> Result<()> {
        table_homes(provider, &self.homes)?;
        self.check_queries(provider)
    }
    /// The queries the table asks for, with the binary as written.
    pub fn query(&self) -> LiveQuery {
        LiveQuery {
            enabled: self.usage.unwrap_or(true),
            binary: self.binary.clone(),
            requests: self.requests.unwrap_or(true),
            programs: self.programs.unwrap_or(true),
        }
    }
    fn check_queries(&self, provider: Provider) -> Result<()> {
        if self.binary.is_some() {
            takes_binary(provider, &format!("binary in [{}]", provider.id()))?;
        }
        for (key, given) in [("requests", self.requests), ("programs", self.programs)] {
            if given.is_some() {
                takes_routes(provider, key)?;
            }
        }
        Ok(())
    }
}

/// Only Claude is asked both by TTAM's own request and by its program, so
/// only its table turns one of them off: every other provider is asked one
/// way, which `usage = false` in its table turns off.
fn takes_routes(provider: Provider, key: &str) -> Result<()> {
    let id = provider.id();
    let asked = match provider {
        Provider::Claude => return Ok(()),
        Provider::Codex => "only by codex app-server",
        Provider::Antigravity | Provider::Cursor | Provider::Grok => "only by TTAM's own request",
    };
    let renewal = match (provider, key) {
        (Provider::Antigravity, "programs") => {
            "; programs = false in [usage] keeps agy models from renewing an expired sign-in"
        }
        _ => "",
    };
    bail!(
        "{key} in [{id}] does not apply: {} is asked {asked}, which usage = false in [{id}] turns off{renewal}",
        provider.label()
    )
}

fn takes_binary(provider: Provider, given: &str) -> Result<()> {
    let spec = provider.spec();
    if spec.executable.is_none() {
        bail!(
            "{given} does not apply to {}: TTAM asks the {} usage endpoint itself and runs no {} executable",
            spec.id,
            spec.product,
            spec.product
        );
    }
    Ok(())
}

/// A provider with one home takes no other.
fn takes_homes(provider: Provider, given: &str) -> Result<()> {
    let spec = provider.spec();
    if !spec.takes_homes() {
        bail!(
            "{given} does not apply to {}: the {} has one home, {}",
            spec.id,
            spec.product,
            spec.default_home.shown()
        );
    }
    Ok(())
}

/// The `homes` of a provider's table, refused for a provider with one home.
fn table_homes(provider: Provider, homes: &BTreeMap<String, PathBuf>) -> Result<()> {
    if homes.is_empty() {
        return Ok(());
    }
    takes_homes(provider, &format!("homes in [{}]", provider.id()))?;
    if homes.len() > crate::homes::HOMES_MAX {
        bail!(
            "At most {} {} homes may be configured",
            crate::homes::HOMES_MAX,
            provider.label()
        );
    }
    for (label, path) in homes {
        check_home(provider, label, path)?;
    }
    Ok(())
}

fn check_home(provider: Provider, label: &str, path: &Path) -> Result<()> {
    check_label(provider, label)?;
    if path.as_os_str().is_empty() {
        bail!("{} home path is empty", provider.label());
    }
    Ok(())
}

fn check_label(provider: Provider, label: &str) -> Result<()> {
    if label.is_empty()
        || label.len() > crate::homes::LABEL_MAX
        || !label
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        bail!(
            "{} home labels require 1–64 ASCII letters, numbers, dots, underscores or hyphens",
            provider.label()
        );
    }
    Ok(())
}

/// A provider's homes: the configured ones, from the file and the command
/// line, then those found without configuration. A command-line home
/// replaces a file home whose label would show as the same account.
fn provider_homes(
    provider: Provider,
    file: BTreeMap<String, PathBuf>,
    args: &[HomeArg],
    env: &Env,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<Vec<Home>> {
    let name = provider.label();
    table_homes(provider, &file)?;
    let mut configured: Vec<(String, PathBuf)> = file.into_iter().collect();
    // [`Given`] holds no label twice.
    for arg in args.iter().filter(|arg| arg.provider == provider) {
        let key = provider.label_key(&arg.label);
        configured.retain(|(old, _)| provider.label_key(old) != key);
        configured.push((arg.label.clone(), arg.path.clone()));
    }
    if configured.len() > crate::homes::HOMES_MAX {
        bail!(
            "At most {} {name} homes may be configured",
            crate::homes::HOMES_MAX
        );
    }
    let mut homes = Vec::new();
    for (label, path) in configured {
        let path = expand_path(&path, &env.user_home)?;
        // The same key as the home ID, also for homes that do not exist
        // and so were not canonicalized.
        if crate::homes::listed(&homes, &path) {
            diagnostics.push(Diagnostic::info(
                "configuration",
                format!("Duplicate {name} home path ignored."),
            ));
            continue;
        }
        let key = provider.label_key(&label);
        if key.is_none() && !crate::homes::is_default_home(provider, &path, &env.user_home) {
            bail!(
                "{name} home label {label} reads as the default {name} home, which it is not: give it another label"
            );
        }
        if let Some(other) = homes
            .iter()
            .find(|home| provider.label_key(&home.label) == key)
        {
            return Err(one_account(provider, &other.label, &label));
        }
        crate::homes::enter(
            &mut homes,
            Home {
                label,
                path,
                origin: crate::model::Origin::Named,
            },
        );
    }
    // The default homes and their siblings are in the user folder.
    let found = crate::watch::reading(crate::watch::Subject::UserFolder, || {
        crate::homes::discover(provider, &env.user_home, env.own[provider].as_deref())
    });
    for found in found {
        if crate::homes::add(
            provider,
            &mut homes,
            found.path,
            Some(&found.name),
            Some(&env.user_home),
            if found.sibling {
                crate::model::Origin::Sibling
            } else {
                crate::model::Origin::Named
            },
        ) == crate::homes::Added::Full
        {
            diagnostics.push(Diagnostic::warning(
                "configuration",
                format!(
                    "{name} home discovery stopped at {} homes.",
                    crate::homes::HOMES_MAX
                ),
            ));
            break;
        }
    }
    Ok(homes)
}

/// A provider's homes for `--home` values given as label and path, with the
/// homes found in `user_home`.
#[cfg(any(test, feature = "test-support"))]
pub fn homes_given(
    provider: Provider,
    user_home: &Path,
    given: &[(&str, &Path)],
) -> Result<Vec<Home>> {
    let mut args = Vec::new();
    for (label, path) in given {
        let mut value = OsString::from(format!("{}:{label}=", provider.id()));
        value.push(path);
        args.push(HomeArg::parse(&value)?);
    }
    let given = Given::new(args, Vec::new())?;
    let env = Env {
        user_home: user_home.to_owned(),
        own: PerProvider::default(),
    };
    provider_homes(
        provider,
        BTreeMap::new(),
        &given.homes,
        &env,
        &mut Vec::new(),
    )
}

/// Two labels of a provider that the views would show as one account.
fn one_account(provider: Provider, first: &str, second: &str) -> anyhow::Error {
    let name = provider.label();
    if first == second {
        anyhow::anyhow!("Duplicate {name} home label: {first}")
    } else {
        anyhow::anyhow!("{name} home labels {first} and {second} would show as one account")
    }
}

/// What resolving the settings takes from the environment.
#[derive(Debug, Clone)]
pub struct Env {
    pub user_home: PathBuf,
    /// Each provider's home variable.
    pub own: PerProvider<Option<OsString>>,
}

impl Env {
    pub fn current() -> Result<Self> {
        Ok(Self {
            user_home: user_home()?,
            own: PerProvider::from_fn(crate::homes::own_variable),
        })
    }
}

impl Settings {
    /// Whether live account usage queries run. Unless configured, they run in the
    /// live view and not in one-shot modes, which stay quick and passive.
    pub fn live_usage_for(&self, interactive: bool) -> bool {
        self.live_usage.unwrap_or(interactive)
    }
    /// The settings `written` in a file, with the command line's `given`
    /// values and interval in `seconds` over them, and the homes found in
    /// `env`.
    pub fn resolve(
        written: Written,
        given: &Given,
        seconds: Option<f64>,
        env: &Env,
    ) -> Result<Self> {
        let interval = interval(
            seconds
                .or(written.interval_seconds)
                .unwrap_or_else(default_interval_seconds),
        )?;
        let mut diagnostics = Vec::new();
        let mut homes = PerProvider::default();
        let mut queries = PerProvider::<LiveQuery>::default();
        for (provider, mut table) in written.providers {
            let written_homes = std::mem::take(&mut table.homes);
            homes[provider] =
                provider_homes(provider, written_homes, &given.homes, env, &mut diagnostics)?;
            table.check_queries(provider)?;
            let mut query = table.query();
            query.requests &= written.requests.unwrap_or(true);
            query.programs &= written.programs.unwrap_or(true);
            query.binary = query
                .binary
                .map(|p| expand_path(&p, &env.user_home))
                .transpose()?;
            queries[provider] = query;
        }
        for arg in &given.binaries {
            // The shell leaves a `~` after `ID=` as it is. Only the tilde is
            // expanded, so a bare name is still looked up on PATH.
            queries[arg.provider].binary = Some(expand_tilde(&arg.path, &env.user_home));
        }
        Ok(Self {
            homes,
            interval,
            diagnostics,
            live_usage: written.live_usage,
            keychain: written.keychain.unwrap_or(false),
            requests: written.requests.unwrap_or(true),
            programs: written.programs.unwrap_or(true),
            queries,
        })
    }

    /// Ask no provider by TTAM's own request, as `--no-usage-requests` says.
    pub fn no_requests(&mut self) {
        self.requests = false;
        for (_, query) in self.queries.iter_mut() {
            query.requests = false;
        }
    }

    /// Start no provider's program, as `--no-usage-programs` says.
    pub fn no_programs(&mut self) {
        self.programs = false;
        for (_, query) in self.queries.iter_mut() {
            query.programs = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// An empty user home and no home variables, so a test finds no real
    /// home.
    fn synthetic_env(root: &Path) -> Env {
        let user_home = root.join("synthetic-user");
        fs::create_dir_all(&user_home).unwrap();
        Env {
            user_home,
            own: PerProvider::default(),
        }
    }

    /// `--home` values.
    fn args(values: &[String]) -> Vec<HomeArg> {
        values
            .iter()
            .map(|value| HomeArg::parse(value.as_ref()).unwrap())
            .collect()
    }

    #[test]
    fn homes_are_found_and_configured_ones_are_added_with_their_labels() {
        let tmp = tempfile::tempdir().unwrap();
        let mut env = synthetic_env(tmp.path());
        let user = &env.user_home;
        let made = |path: PathBuf| {
            fs::create_dir_all(&path).unwrap();
            fs::canonicalize(&path).unwrap()
        };
        let claude = made(user.join(".claude"));
        let second = made(user.join(".claude-2"));
        fs::write(second.join(".claude.json"), "{}").unwrap();
        let codex = made(user.join(".codex"));
        let sibling = made(user.join(".codex-work"));
        fs::write(sibling.join("installation_id"), "").unwrap();
        let own = made(tmp.path().join("own-codex"));
        env.own[Provider::Codex] = Some(own.clone().into_os_string());
        let work = made(tmp.path().join("work-claude"));
        let load = |homes: &[String]| {
            let mut written = Written::default();
            written.providers[Provider::Claude].homes = BTreeMap::from([
                ("main".to_owned(), second.clone()),
                ("work".to_owned(), tmp.path().join("missing")),
            ]);
            Settings::resolve(
                written,
                &Given::new(args(homes), Vec::new()).unwrap(),
                None,
                &env,
            )
            .unwrap()
        };
        let labels = |homes: &[Home]| -> Vec<(String, PathBuf)> {
            homes
                .iter()
                .map(|h| (h.label.clone(), h.path.clone()))
                .collect()
        };
        // Configured homes first, a configured label wins for a found path,
        // and a missing configured home stays listed.
        let config = load(&[]);
        let missing = config.homes[Provider::Claude][1].path.clone();
        assert_eq!(
            labels(&config.homes[Provider::Claude]),
            [
                ("main".into(), second.clone()),
                ("work".into(), missing),
                ("claude".into(), claude.clone()),
            ]
        );
        assert_eq!(
            labels(&config.homes[Provider::Codex]),
            [
                ("codex".into(), codex),
                ("own-codex".into(), own),
                ("codex-work".into(), sibling)
            ]
        );
        // Only a sibling goes when its directory does.
        use crate::model::Origin::{Named, Sibling};
        let origins = |homes: &[Home]| homes.iter().map(|h| h.origin).collect::<Vec<_>>();
        assert_eq!(origins(&config.homes[Provider::Claude]), [Named; 3]);
        assert_eq!(
            origins(&config.homes[Provider::Codex]),
            [Named, Named, Sibling]
        );
        // The command line replaces a file home with the same label.
        let config = load(&[format!("claude:work={}", work.display())]);
        assert_eq!(
            labels(&config.homes[Provider::Claude]),
            [
                ("main".into(), second.clone()),
                ("work".into(), work.clone()),
                ("claude".into(), claude),
            ]
        );
        assert!(config.diagnostics.is_empty(), "{:?}", config.diagnostics);
        // The same label for another provider is another home.
        let twice = [
            format!("claude:a={}", work.display()),
            format!("claude:a={}", work.display()),
        ];
        let error = Given::new(args(&twice), Vec::new()).unwrap_err();
        assert!(
            error.to_string().contains("Duplicate Claude home label"),
            "{error}"
        );
        let config = load(&[
            format!("claude:a={}", work.display()),
            format!("codex:a={}", work.display()),
        ]);
        assert_eq!(config.homes[Provider::Codex][0].label, "a");
    }

    #[test]
    fn a_label_of_the_default_home_is_refused_for_another_home() {
        let tmp = tempfile::tempdir().unwrap();
        let env = synthetic_env(tmp.path());
        let (one, two) = (tmp.path().join("one"), tmp.path().join("two"));
        for label in ["default", "codex", "Codex-Default"] {
            let error = homes_given(Provider::Codex, &env.user_home, &[(label, &one)]).unwrap_err();
            assert!(
                error.to_string().contains("reads as the default"),
                "{error}"
            );
        }
        let error = homes_given(
            Provider::Codex,
            &env.user_home,
            &[("work", &one), ("codex-work", &two)],
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("would show as one account"),
            "{error}"
        );
        let default = crate::homes::default_home(Provider::Codex, &env.user_home);
        let homes = homes_given(
            Provider::Codex,
            &env.user_home,
            &[("default", &default), ("work", &one)],
        )
        .unwrap();
        assert_eq!(homes.len(), 2);
    }

    #[test]
    fn home_and_binary_options_name_a_provider_by_its_id() {
        let home = HomeArg::parse("codex:personal=C:\\Users\\Example\\.codex".as_ref()).unwrap();
        assert_eq!(
            home,
            HomeArg {
                provider: Provider::Codex,
                label: "personal".into(),
                path: PathBuf::from("C:\\Users\\Example\\.codex"),
            }
        );
        let binary = BinaryArg::parse("claude=C:\\Tools\\claude.exe".as_ref()).unwrap();
        assert_eq!(binary.provider, Provider::Claude);
        assert_eq!(binary.path, PathBuf::from("C:\\Tools\\claude.exe"));
        for (value, error) in [
            ("nope:work=/tmp", "unknown provider \"nope\" in --home"),
            ("Claude:work=/tmp", "unknown provider \"Claude\" in --home"),
            ("claude:bad:label=/tmp", "home labels require"),
            ("claude:work=", "home path is empty"),
            // A bare path, or the old LABEL=PATH, names no provider.
            ("/srv/claude-work", "use --home ID:LABEL=PATH"),
            ("work=C:\\claude", "use --home ID:LABEL=PATH"),
            ("claude:/srv/claude-work", "use --home ID:LABEL=PATH"),
        ] {
            let message = HomeArg::parse(value.as_ref()).unwrap_err().to_string();
            assert!(message.contains(error), "{value}: {message}");
        }
        for (value, error) in [
            ("nope=/opt/nope", "unknown provider \"nope\" in --binary"),
            ("/opt/codex", "use --binary ID=PATH"),
            ("codex=", "executable path is empty"),
        ] {
            let message = BinaryArg::parse(value.as_ref()).unwrap_err().to_string();
            assert!(message.contains(error), "{value}: {message}");
        }
        // The error lists the providers there are.
        let message = BinaryArg::parse("nope=/x".as_ref())
            .unwrap_err()
            .to_string();
        let ids = crate::providers::joined(|spec| spec.id, "and");
        assert!(
            message.ends_with(&format!("the providers are {ids}")) && ids.contains("claude, codex"),
            "{message}"
        );
    }

    #[test]
    fn a_binary_option_wins_over_the_file_and_expands_a_tilde() {
        let tmp = tempfile::tempdir().unwrap();
        let env = synthetic_env(tmp.path());
        let load = |values: &[&str]| {
            let binaries: Vec<BinaryArg> = values
                .iter()
                .map(|v| BinaryArg::parse(v.as_ref()).unwrap())
                .collect();
            let mut written = Written::default();
            written.providers[Provider::Codex].binary = Some("/opt/file-codex".into());
            Settings::resolve(written, &Given::new(Vec::new(), binaries)?, None, &env)
        };
        let config = load(&["codex=~/bin/codex", "claude=claude-beta"]).unwrap();
        assert_eq!(
            config.queries[Provider::Codex].binary,
            Some(env.user_home.join("bin/codex"))
        );
        // A bare name stays a name, for the PATH lookup.
        assert_eq!(
            config.queries[Provider::Claude].binary,
            Some(PathBuf::from("claude-beta"))
        );
        let error = load(&["codex=/a", "codex=/b"]).unwrap_err();
        assert_eq!(error.to_string(), "--binary names codex more than once");
    }

    /// `prefix` and a code unit no UTF-8 string holds.
    fn not_utf8(prefix: &str) -> OsString {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let mut bytes = prefix.as_bytes().to_vec();
            bytes.push(0xff);
            OsString::from_vec(bytes)
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;
            let mut wide: Vec<u16> = prefix.encode_utf16().collect();
            wide.push(0xd800);
            OsString::from_wide(&wide)
        }
    }

    #[test]
    fn a_tilde_binary_keeps_a_path_that_is_not_utf8() {
        let tmp = tempfile::tempdir().unwrap();
        let env = synthetic_env(tmp.path());
        let binary = BinaryArg {
            provider: Provider::Codex,
            path: Path::new("~").join(not_utf8("codex-")),
        };
        let config = Settings::resolve(
            Written::default(),
            &Given::new(Vec::new(), vec![binary]).unwrap(),
            None,
            &env,
        )
        .unwrap();
        assert_eq!(
            config.queries[Provider::Codex].binary,
            Some(env.user_home.join(not_utf8("codex-")))
        );
    }

    #[test]
    fn rejects_unusable_cadence() {
        for value in [0.0, -1.0, 0.1, 61.0, f64::NAN, f64::INFINITY] {
            assert!(interval(value).is_err());
        }
        assert!(interval(0.25).is_ok());
    }
    #[test]
    fn absent_home_spellings_collapse_to_one_home_and_one_id() {
        let tmp = tempfile::tempdir().unwrap();
        let env = synthetic_env(tmp.path());
        // Neither directory exists, so canonicalization cannot unify them.
        let base = tmp.path().join("missing").join(".codex");
        let plain = base.display().to_string();
        let mut spellings = vec![format!("{plain}/")];
        if cfg!(windows) {
            spellings.push(plain.replace('\\', "/"));
            spellings.push(format!("{}\\", plain.to_uppercase()));
        }
        let mut values = vec![format!("codex:a={plain}")];
        values.extend(
            spellings
                .iter()
                .enumerate()
                .map(|(n, spelling)| format!("codex:alias{n}={spelling}")),
        );
        values.push(format!(
            "codex:other={}",
            tmp.path().join("missing").join(".codex-other").display()
        ));
        let given = Given::new(args(&values), Vec::new()).unwrap();
        let loaded = Settings::resolve(Written::default(), &given, None, &env).unwrap();
        assert_eq!(
            loaded.homes[Provider::Codex].len(),
            2,
            "{:?}",
            loaded.homes[Provider::Codex]
        );
        assert_eq!(loaded.homes[Provider::Codex][0].label, "a");
        assert_eq!(loaded.homes[Provider::Codex][1].label, "other");
        let duplicates = loaded
            .diagnostics
            .iter()
            .filter(|d| d.message == "Duplicate Codex home path ignored.")
            .count();
        assert_eq!(duplicates, spellings.len());
        let ids: HashSet<_> = loaded.homes[Provider::Codex]
            .iter()
            .map(|h| h.id(crate::model::Provider::Codex))
            .collect();
        assert_eq!(ids.len(), 2);
        for spelling in &spellings {
            let id = crate::wire::home_id(crate::model::Provider::Codex, Path::new(spelling));
            assert_eq!(
                id,
                loaded.homes[Provider::Codex][0].id(crate::model::Provider::Codex),
                "{spelling}"
            );
        }
    }
}
