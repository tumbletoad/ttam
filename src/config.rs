use crate::model::{Diagnostic, Home, PerProvider, Provider};
use anyhow::{Context, Result, bail};
use clap_lex::OsStrExt;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashSet},
    ffi::{OsStr, OsString},
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Debug, Clone)]
pub struct Config {
    pub homes: PerProvider<Vec<Home>>,
    pub interval: Duration,
    pub diagnostics: Vec<Diagnostic>,
    pub theme: String,
    /// Live account queries. `None` means not configured: on in the live
    /// view, off in one-shot modes. Resolved before a collector is built.
    /// The master switch over every provider's own.
    pub live_usage: Option<bool>,
    /// Live queries read the sign-ins that Claude Code, Antigravity and the
    /// Cursor CLI keep in the macOS keychain. Off by default; no effect on
    /// other systems.
    pub keychain: bool,
    pub queries: PerProvider<LiveQuery>,
    /// Pane visibility and layout of the live view.
    pub layout: LayoutSettings,
    /// The configuration file that was read, if one existed.
    pub loaded_from: Option<PathBuf>,
    /// Where a saved change goes: the file that was read, or the default
    /// path when none existed. `None` when settings must not be saved, as in
    /// the demo.
    pub save_path: Option<PathBuf>,
    /// Where the file came from and its text, for the settings page.
    pub file: ConfigFile,
}

/// How the configuration file was chosen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConfigOrigin {
    /// `~/.ttam/config.toml`.
    #[default]
    Default,
    /// Given with `--config`.
    Explicit,
}

/// The configuration file as the settings page starts from it.
#[derive(Clone, Debug, Default)]
pub struct ConfigFile {
    pub origin: ConfigOrigin,
    /// The text that was read. Empty when no file was read.
    pub text: String,
}

/// A provider's live usage queries: `usage` and `binary` in its table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveQuery {
    /// Off: the provider's homes are never queried, whatever
    /// [`Config::live_usage`] says.
    pub enabled: bool,
    /// The executable a query runs, when not found on `PATH`.
    pub binary: Option<PathBuf>,
    /// Claude only: whether its usage resets are asked beside its usage,
    /// which TTAM does with the home's saved sign-in (`reset_credits`).
    pub reset_credits: bool,
}

impl Default for LiveQuery {
    fn default() -> Self {
        Self {
            enabled: true,
            binary: None,
            reset_credits: true,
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

/// The largest configuration file that is read or written.
pub const CONFIG_MAX_BYTES: usize = 64 * 1024;

/// The panes of the live view.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Pane {
    /// Account usage (the PLAN card).
    Plan,
    /// The session table.
    Agents,
    Details,
    Events,
    Helpers,
    Coverage,
}

impl Pane {
    pub const ALL: [Pane; 6] = [
        Pane::Plan,
        Pane::Agents,
        Pane::Details,
        Pane::Events,
        Pane::Helpers,
        Pane::Coverage,
    ];
    pub fn name(self) -> &'static str {
        match self {
            Pane::Plan => "plan",
            Pane::Agents => "agents",
            Pane::Details => "details",
            Pane::Events => "events",
            Pane::Helpers => "helpers",
            Pane::Coverage => "coverage",
        }
    }
    pub fn from_name(name: &str) -> Option<Pane> {
        Pane::ALL.into_iter().find(|pane| pane.name() == name)
    }
}

/// Which panes are shown. The agents pane is always shown. DETAILS has no
/// switch: the live view shows it while a session is selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Panes {
    pub plan: bool,
    pub events: bool,
    pub helpers: bool,
    pub coverage: bool,
}

impl Default for Panes {
    fn default() -> Self {
        Self {
            plan: true,
            events: true,
            helpers: false,
            coverage: false,
        }
    }
}

impl Panes {
    /// Whether a pane with a switch is on. The agents pane is always on, and
    /// DETAILS, which follows the selection, is never on here.
    pub fn shown(&self, pane: Pane) -> bool {
        match pane {
            Pane::Agents => true,
            Pane::Details => false,
            Pane::Plan => self.plan,
            Pane::Events => self.events,
            Pane::Helpers => self.helpers,
            Pane::Coverage => self.coverage,
        }
    }
    /// Show or hide a pane with a switch. The agents pane stays shown and
    /// DETAILS follows the selection.
    pub fn set(&mut self, pane: Pane, shown: bool) {
        match pane {
            Pane::Agents | Pane::Details => {}
            Pane::Plan => self.plan = shown,
            Pane::Events => self.events = shown,
            Pane::Helpers => self.helpers = shown,
            Pane::Coverage => self.coverage = shown,
        }
    }
}

/// The resolved `[panes]` and `[layout]` settings. The live view keeps a copy
/// it can replace at run time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayoutSettings {
    /// Panes shown at start.
    pub panes: Panes,
    /// Panes from top to bottom.
    pub order: [Pane; 6],
    /// Panes kept longest first when the terminal is too short.
    pub priority: [Pane; 6],
    /// Terminal width from which the cards below share a row in two columns.
    pub two_columns_width: u16,
    /// Terminal width from which they may use three columns.
    pub three_columns_width: u16,
    /// Stack HELPERS and COVERAGE in one column next to EVENTS when there is
    /// room.
    pub stack_helpers_coverage: bool,
    /// Extra spaces in every horizontal gap between columns and between the
    /// items of the top bar, within [`SPACING`].
    pub spacing: u8,
}

impl Default for LayoutSettings {
    fn default() -> Self {
        Self {
            panes: Panes::default(),
            order: Pane::ALL,
            priority: [
                Pane::Agents,
                Pane::Plan,
                Pane::Events,
                Pane::Details,
                Pane::Helpers,
                Pane::Coverage,
            ],
            two_columns_width: 150,
            three_columns_width: 240,
            stack_helpers_coverage: true,
            spacing: 1,
        }
    }
}

/// The accepted values of `layout.spacing`.
pub const SPACING: std::ops::RangeInclusive<i64> = 0..=2;
/// The smallest and largest accepted column thresholds.
pub const COLUMN_WIDTHS: std::ops::RangeInclusive<i64> = 40..=1000;
/// The smallest and largest accepted collection interval in seconds.
pub const INTERVAL_SECONDS: std::ops::RangeInclusive<f64> = 0.25..=60.0;
/// The collection interval when none is configured.
pub fn default_interval_seconds() -> f64 {
    if cfg!(windows) { 3.0 } else { 1.0 }
}

/// The file's top level. Each provider has a table named after its ID, so a
/// new provider adds no key names; serde's derive cannot take a key set built
/// from [`Provider::ALL`], hence the hand-written [`Deserialize`].
#[derive(Debug, Default)]
struct FileConfig {
    providers: PerProvider<ProviderConfig>,
    interval_seconds: Option<f64>,
    theme: Option<String>,
    usage: UsageConfig,
    panes: PanesConfig,
    layout: LayoutConfig,
}

/// A top-level key.
enum Key {
    Interval,
    Theme,
    Usage,
    Panes,
    Layout,
    Provider(Provider),
}

const SETTING_KEYS: [&str; 5] = ["interval_seconds", "theme", "usage", "panes", "layout"];

/// Every top-level key, for the error that names an unknown one.
static KEYS: std::sync::LazyLock<Vec<&'static str>> = std::sync::LazyLock::new(|| {
    SETTING_KEYS
        .into_iter()
        .chain(Provider::ALL.map(Provider::id))
        .collect()
});

impl<'de> Deserialize<'de> for Key {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = Key;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a configuration key")
            }
            fn visit_str<E: serde::de::Error>(self, key: &str) -> Result<Key, E> {
                Ok(match key {
                    "interval_seconds" => Key::Interval,
                    "theme" => Key::Theme,
                    "usage" => Key::Usage,
                    "panes" => Key::Panes,
                    "layout" => Key::Layout,
                    _ => match Provider::from_id(key) {
                        Some(provider) => Key::Provider(provider),
                        None => return Err(E::unknown_field(key, KEYS.as_slice())),
                    },
                })
            }
        }
        deserializer.deserialize_identifier(Visitor)
    }
}

impl<'de> Deserialize<'de> for FileConfig {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = FileConfig;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a TTAM configuration")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<FileConfig, A::Error> {
                let mut file = FileConfig::default();
                while let Some(key) = map.next_key()? {
                    match key {
                        Key::Interval => file.interval_seconds = Some(map.next_value()?),
                        Key::Theme => file.theme = Some(map.next_value()?),
                        Key::Usage => file.usage = map.next_value()?,
                        Key::Panes => file.panes = map.next_value()?,
                        Key::Layout => file.layout = map.next_value()?,
                        Key::Provider(provider) => file.providers[provider] = map.next_value()?,
                    }
                }
                Ok(file)
            }
        }
        deserializer.deserialize_map(Visitor)
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PanesConfig {
    /// Accepted only as `true`: the agents pane cannot be hidden.
    agents: Option<bool>,
    plan: Option<bool>,
    events: Option<bool>,
    helpers: Option<bool>,
    coverage: Option<bool>,
}
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct LayoutConfig {
    order: Option<Vec<String>>,
    priority: Option<Vec<String>>,
    two_columns_width: Option<i64>,
    three_columns_width: Option<i64>,
    stack_helpers_coverage: Option<bool>,
    spacing: Option<i64>,
}
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct UsageConfig {
    live: Option<bool>,
    keychain: Option<bool>,
}
/// A provider's table, `[<id>]`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderConfig {
    /// Homes to add to the ones found, label = path.
    #[serde(default)]
    homes: BTreeMap<String, PathBuf>,
    binary: Option<PathBuf>,
    usage: Option<bool>,
    reset_credits: Option<bool>,
}

pub fn user_home() -> Result<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .context("Cannot find your home directory; set HOME or USERPROFILE")
}
/// `~/.ttam/config.toml`.
pub fn default_config_path() -> Result<PathBuf> {
    Ok(user_home()?.join(".ttam").join("config.toml"))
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

/// A provider asked without an executable has no binary to name.
/// Only Claude has usage resets to ask.
fn takes_reset_credits(provider: Provider, given: Option<bool>) -> Result<()> {
    if given.is_some() && provider != Provider::Claude {
        bail!(
            "reset_credits in [{}] does not apply: only Claude accounts have usage resets",
            provider.id()
        );
    }
    Ok(())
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
        homes.push(Home {
            label,
            path,
            origin: crate::model::Origin::Named,
        });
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
#[cfg(test)]
pub(crate) fn homes_given(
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

/// What the loader takes from the environment.
#[derive(Debug, Clone)]
struct Env {
    user_home: PathBuf,
    /// Each provider's home variable.
    own: PerProvider<Option<OsString>>,
}

impl Env {
    fn current() -> Result<Self> {
        Ok(Self {
            user_home: user_home()?,
            own: PerProvider::from_fn(crate::homes::own_variable),
        })
    }
}

/// The configuration file to read, if any, and where saves go.
#[derive(Debug)]
struct Source {
    read: Option<PathBuf>,
    save: PathBuf,
    origin: ConfigOrigin,
}

/// `--config` wins over the default file.
fn config_source(explicit: Option<&Path>, default: &Path) -> Source {
    if let Some(path) = explicit {
        return Source {
            read: Some(path.to_path_buf()),
            save: path.to_path_buf(),
            origin: ConfigOrigin::Explicit,
        };
    }
    // Anything but a missing file is read, so a file that cannot be opened
    // is an error rather than silently skipped.
    let exists = |path: &Path| !matches!(fs::metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    Source {
        read: exists(default).then(|| default.to_path_buf()),
        save: default.to_path_buf(),
        origin: ConfigOrigin::Default,
    }
}

const TOO_LARGE: &str = "Config must be a regular file smaller than 64 KiB";

fn read_text(path: &Path) -> Result<String> {
    let meta = fs::metadata(path).context("Cannot open configuration file")?;
    if !meta.is_file() || meta.len() > CONFIG_MAX_BYTES as u64 {
        bail!(TOO_LARGE);
    }
    let mut text = String::new();
    fs::File::open(path)
        .and_then(|file| {
            use std::io::Read as _;
            file.take(CONFIG_MAX_BYTES as u64 + 1)
                .read_to_string(&mut text)
        })
        .context("Cannot read config file")?;
    if text.len() > CONFIG_MAX_BYTES {
        bail!(TOO_LARGE);
    }
    Ok(text)
}

fn parse_file(text: &str) -> Result<FileConfig> {
    toml::from_str(text).context("Invalid TTAM configuration")
}

fn check_theme(theme: &str) -> Result<()> {
    if !matches!(theme, "auto" | "dark" | "light" | "ansi") {
        bail!("theme must be auto, dark, light or ansi");
    }
    Ok(())
}

const PANE_NAMES: &str = "plan, agents, details, events, helpers and coverage";

/// A permutation of the six panes.
fn pane_list(key: &str, names: &[String]) -> Result<[Pane; 6]> {
    let mut panes = Vec::with_capacity(Pane::ALL.len());
    for name in names {
        let Some(pane) = Pane::from_name(name) else {
            bail!("{key}: unknown pane {name:?}; the panes are {PANE_NAMES}");
        };
        if panes.contains(&pane) {
            bail!("{key} lists {name} more than once");
        }
        panes.push(pane);
    }
    panes
        .try_into()
        .map_err(|_| anyhow::anyhow!("{key} must list each pane once: {PANE_NAMES}"))
}

fn layout_settings(panes: PanesConfig, layout: LayoutConfig) -> Result<LayoutSettings> {
    let defaults = LayoutSettings::default();
    if panes.agents == Some(false) {
        bail!("panes.agents cannot be false: the agents pane is always shown");
    }
    let width = |key: &str, value: Option<i64>, default: u16| -> Result<u16> {
        match value {
            None => Ok(default),
            Some(value) if COLUMN_WIDTHS.contains(&value) => Ok(value as u16),
            Some(value) => bail!(
                "layout.{key} must be between {} and {} columns, not {value}",
                COLUMN_WIDTHS.start(),
                COLUMN_WIDTHS.end()
            ),
        }
    };
    let two_columns_width = width(
        "two_columns_width",
        layout.two_columns_width,
        defaults.two_columns_width,
    )?;
    let three_columns_width = width(
        "three_columns_width",
        layout.three_columns_width,
        defaults.three_columns_width,
    )?;
    if two_columns_width > three_columns_width {
        bail!(
            "layout.two_columns_width ({two_columns_width}) must not be larger than layout.three_columns_width ({three_columns_width})"
        );
    }
    let spacing = match layout.spacing {
        None => defaults.spacing,
        Some(value) if SPACING.contains(&value) => value as u8,
        Some(value) => bail!("layout.spacing must be 0, 1 or 2, not {value}"),
    };
    let shown = defaults.panes;
    Ok(LayoutSettings {
        panes: Panes {
            plan: panes.plan.unwrap_or(shown.plan),
            events: panes.events.unwrap_or(shown.events),
            helpers: panes.helpers.unwrap_or(shown.helpers),
            coverage: panes.coverage.unwrap_or(shown.coverage),
        },
        order: match layout.order {
            Some(names) => pane_list("layout.order", &names)?,
            None => defaults.order,
        },
        priority: match layout.priority {
            Some(names) => pane_list("layout.priority", &names)?,
            None => defaults.priority,
        },
        two_columns_width,
        three_columns_width,
        stack_helpers_coverage: layout
            .stack_helpers_coverage
            .unwrap_or(defaults.stack_helpers_coverage),
        spacing,
    })
}

impl Config {
    /// Whether live account usage queries run. Unless configured, they run in the
    /// live view and not in one-shot modes, which stay quick and passive.
    pub fn live_usage_for(&self, interactive: bool) -> bool {
        self.live_usage.unwrap_or(interactive)
    }
    /// Load the configuration with the `--home` and `--binary` values
    /// `given`.
    pub fn load(file: Option<&Path>, given: &Given, seconds: Option<f64>) -> Result<Self> {
        crate::watch::reading(crate::watch::Subject::Config, || {
            let source = config_source(file, &default_config_path()?);
            Self::load_from(source, &Env::current()?, given, seconds)
        })
    }
    fn load_from(source: Source, env: &Env, given: &Given, seconds: Option<f64>) -> Result<Self> {
        let home = &env.user_home;
        let text = match &source.read {
            Some(path) => read_text(path)?,
            None => String::new(),
        };
        let mut loaded = parse_file(&text)?;
        let layout = layout_settings(
            std::mem::take(&mut loaded.panes),
            std::mem::take(&mut loaded.layout),
        )?;
        let interval = interval(
            seconds
                .or(loaded.interval_seconds)
                .unwrap_or_else(default_interval_seconds),
        )?;
        let theme = loaded.theme.take().unwrap_or_else(|| "auto".into());
        check_theme(&theme)?;
        let mut diagnostics = Vec::new();
        let mut configured = PerProvider::default();
        let mut queries = PerProvider::<LiveQuery>::default();
        for (provider, table) in std::mem::take(&mut loaded.providers) {
            configured[provider] =
                provider_homes(provider, table.homes, &given.homes, env, &mut diagnostics)?;
            if table.binary.is_some() {
                takes_binary(provider, &format!("binary in [{}]", provider.id()))?;
            }
            takes_reset_credits(provider, table.reset_credits)?;
            queries[provider] = LiveQuery {
                enabled: table.usage.unwrap_or(true),
                binary: table.binary.map(|p| expand_path(&p, home)).transpose()?,
                reset_credits: table.reset_credits.unwrap_or(true),
            };
        }
        for arg in &given.binaries {
            // The shell leaves a `~` after `ID=` as it is. Only the tilde is
            // expanded, so a bare name is still looked up on PATH.
            queries[arg.provider].binary = Some(expand_tilde(&arg.path, home));
        }
        Ok(Self {
            homes: configured,
            interval,
            diagnostics,
            theme,
            live_usage: loaded.usage.live,
            keychain: loaded.usage.keychain.unwrap_or(false),
            queries,
            layout,
            loaded_from: source.read,
            save_path: Some(source.save),
            file: ConfigFile {
                origin: source.origin,
                text,
            },
        })
    }
}
/// The settings a configuration file holds, checked with the loader's rules.
/// Keys that are not set are `None`. The layout is resolved with its defaults,
/// so the default value is an empty file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FileSettings {
    pub theme: Option<String>,
    pub interval_seconds: Option<f64>,
    pub layout: LayoutSettings,
    pub live_usage: Option<bool>,
    pub keychain: Option<bool>,
    /// Each binary as written, not expanded.
    pub queries: PerProvider<LiveQuery>,
    pub homes: PerProvider<Vec<(String, PathBuf)>>,
}

impl FileSettings {
    /// Parse a configuration file's text and check it as the loader does.
    pub fn parse(text: &str) -> Result<Self> {
        if text.len() > CONFIG_MAX_BYTES {
            bail!(TOO_LARGE);
        }
        let mut file = parse_file(text)?;
        let layout = layout_settings(
            std::mem::take(&mut file.panes),
            std::mem::take(&mut file.layout),
        )?;
        if let Some(seconds) = file.interval_seconds {
            interval(seconds)?;
        }
        if let Some(theme) = &file.theme {
            check_theme(theme)?;
        }
        let mut homes = PerProvider::<Vec<(String, PathBuf)>>::default();
        let mut queries = PerProvider::<LiveQuery>::default();
        for (provider, table) in file.providers {
            table_homes(provider, &table.homes)?;
            if table.binary.is_some() {
                takes_binary(provider, &format!("binary in [{}]", provider.id()))?;
            }
            takes_reset_credits(provider, table.reset_credits)?;
            homes[provider] = table.homes.into_iter().collect();
            queries[provider] = LiveQuery {
                enabled: table.usage.unwrap_or(true),
                binary: table.binary,
                reset_credits: table.reset_credits.unwrap_or(true),
            };
        }
        Ok(Self {
            queries,
            theme: file.theme,
            interval_seconds: file.interval_seconds,
            layout,
            live_usage: file.usage.live,
            keychain: file.usage.keychain,
            homes,
        })
    }
}

/// A new value for one key of the configuration file.
#[derive(Clone, Debug, PartialEq)]
pub enum SettingValue {
    Bool(bool),
    Integer(i64),
    /// Written as an integer when it is a whole number.
    Float(f64),
    Text(String),
    List(Vec<String>),
}

impl SettingValue {
    fn to_toml(&self) -> toml_edit::Value {
        match self {
            Self::Bool(value) => (*value).into(),
            Self::Integer(value) => (*value).into(),
            Self::Float(value) if value.fract() == 0.0 && value.abs() < 1e15 => {
                (*value as i64).into()
            }
            Self::Float(value) => (*value).into(),
            Self::Text(value) => value.as_str().into(),
            Self::List(items) => {
                toml_edit::Value::Array(items.iter().map(String::as_str).collect())
            }
        }
    }
}

/// Set or remove (`None`) one key in a configuration file's text and return
/// the new text. `key` is the dotted path as written in the file, for example
/// `layout.two_columns_width`. Comments, key order and formatting elsewhere
/// are kept. A missing table is created. A removed key takes the comment
/// lines directly above it along. Comments further up, apart from it by a
/// blank line, stay in the file. The result is checked with the loader's
/// rules, and their error is returned when it would not load.
pub fn edit_config_text(text: &str, key: &str, value: Option<&SettingValue>) -> Result<String> {
    use toml_edit::{DocumentMut, Item, TableLike, Value};
    if text.len() > CONFIG_MAX_BYTES {
        bail!(TOO_LARGE);
    }
    let mut doc: DocumentMut = text.parse().context("Invalid TTAM configuration")?;
    let parts: Vec<&str> = key.split('.').collect();
    let Some((name, tables)) = parts.split_last() else {
        bail!("empty key");
    };
    let mut table: Option<&mut dyn TableLike> = Some(doc.as_table_mut());
    for part in tables {
        let Some(current) = table.take() else { break };
        if value.is_none() && current.get(part).is_none() {
            // Nothing to remove.
            break;
        }
        let item = current.entry(part).or_insert(toml_edit::table());
        table = Some(
            item.as_table_like_mut()
                .with_context(|| format!("{part} is not a table"))?,
        );
    }
    // Comments above a removed key that are not about it, to put back.
    let mut orphans = None;
    if let Some(table) = table {
        match value {
            None => {
                let kept = table
                    .key(name)
                    .and_then(|key| key.leaf_decor().prefix())
                    .and_then(|prefix| prefix.as_str())
                    .and_then(unrelated_comments);
                // The next key written in this table's body, which takes them.
                let next = table
                    .iter()
                    .skip_while(|(key, _)| key != name)
                    .skip(1)
                    .find(|(_, item)| {
                        !item.is_array_of_tables()
                            && !item.as_table().is_some_and(|table| !table.is_dotted())
                    })
                    .map(|(key, _)| key.to_owned());
                table.remove(name);
                if let Some(kept) = kept {
                    match next.and_then(|next| table.key_mut(&next)) {
                        Some(mut key) => prepend(key.leaf_decor_mut(), &kept),
                        None => orphans = Some(kept),
                    }
                }
            }
            Some(value) => match (table.get_mut(name), value) {
                (Some(Item::Value(Value::Array(array))), SettingValue::List(items))
                    if array.len() == items.len() =>
                {
                    // Reorder in place, so a multi-line list keeps its layout.
                    for (index, item) in items.iter().enumerate() {
                        array.replace(index, item.as_str());
                    }
                }
                (Some(Item::Value(old)), _) => {
                    let decor = old.decor().clone();
                    *old = value.to_toml();
                    *old.decor_mut() = decor;
                }
                _ => {
                    table.insert(name, Item::Value(value.to_toml()));
                }
            },
        }
    }
    if let Some(kept) = orphans {
        // The key was its table's last: the comments go above the next table
        // header, or to the end of the file.
        match next_header(&mut doc, tables) {
            Some(header) => prepend(header.decor_mut(), &kept),
            None => {
                let trailing = doc.trailing().as_str().unwrap_or("").to_owned();
                doc.set_trailing(format!("{}\n{trailing}", kept.trim_end()));
            }
        }
    }
    let text = doc.to_string();
    FileSettings::parse(&text)?;
    Ok(text)
}

/// The part of a removed key's prefix that is not about the key: the lines
/// above the comment lines that touch it. `None` when that holds no comment.
fn unrelated_comments(prefix: &str) -> Option<String> {
    let mut lines: Vec<&str> = prefix.split_inclusive('\n').collect();
    // The last piece is the key's own indentation.
    if lines.last().is_some_and(|line| !line.ends_with('\n')) {
        lines.pop();
    }
    while lines
        .last()
        .is_some_and(|line| line.trim_start().starts_with('#'))
    {
        lines.pop();
    }
    let kept = lines.concat();
    // A prefix holds only whitespace and comments.
    kept.contains('#').then_some(kept)
}

fn prepend(decor: &mut toml_edit::Decor, text: &str) {
    let old = decor
        .prefix()
        .and_then(|prefix| prefix.as_str())
        .unwrap_or("")
        .to_owned();
    // One blank line between them is enough.
    let text = if old.starts_with('\n') || old.starts_with("\r\n") {
        format!("{}\n", text.trim_end())
    } else {
        text.to_owned()
    };
    decor.set_prefix(format!("{text}{old}"));
}

/// The first table header written after the table at `path`. The root table
/// comes before every header.
fn next_header<'a>(
    doc: &'a mut toml_edit::DocumentMut,
    path: &[&str],
) -> Option<&'a mut toml_edit::Table> {
    fn headers(
        table: &toml_edit::Table,
        path: &mut Vec<String>,
        out: &mut Vec<(isize, Vec<String>)>,
    ) {
        for (key, item) in table.iter() {
            if let Some(sub) = item.as_table() {
                path.push(key.to_owned());
                if !sub.is_implicit()
                    && !sub.is_dotted()
                    && let Some(position) = sub.position()
                {
                    out.push((position, path.clone()));
                }
                headers(sub, path, out);
                path.pop();
            }
        }
    }
    let mut all = Vec::new();
    headers(doc.as_table(), &mut Vec::new(), &mut all);
    let after = if path.is_empty() {
        isize::MIN
    } else {
        let mut table = doc.as_table();
        for part in path {
            table = table.get(part)?.as_table()?;
        }
        if table.is_implicit() || table.is_dotted() {
            return None;
        }
        table.position()?
    };
    let (_, next) = all
        .into_iter()
        .filter(|(position, _)| *position > after)
        .min_by_key(|(position, _)| *position)?;
    let mut table = doc.as_table_mut();
    for part in &next {
        table = table.get_mut(part)?.as_table_mut()?;
    }
    Some(table)
}

/// The outcome of a saved change.
#[derive(Debug)]
pub struct Saved {
    /// The file's new text.
    pub text: String,
    /// Whether the file exists after this change.
    pub exists: bool,
}

/// Apply one change to the configuration file at `path`, as
/// [`edit_config_text`] does, and write it atomically: a temporary file in
/// the same directory is renamed over the old one. The file is read first,
/// so a change made on disk by hand is kept. The directory and the file are
/// created when missing. Nothing is written when the file cannot be read or
/// parsed, or the change would not load.
pub fn save_setting(path: &Path, key: &str, value: Option<&SettingValue>) -> Result<Saved> {
    // A linked file is updated in place of the link.
    let target = match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            fs::canonicalize(path).context("Cannot follow the configuration file link")?
        }
        _ => path.to_path_buf(),
    };
    let (current, missing) = match fs::metadata(&target) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (String::new(), true),
        _ => (read_text(&target)?, false),
    };
    let text = edit_config_text(&current, key, value)?;
    let write = text != current;
    if write {
        write_atomically(&target, &text)?;
    }
    Ok(Saved {
        text,
        exists: !missing || write,
    })
}

fn write_atomically(path: &Path, text: &str) -> Result<()> {
    use std::io::Write as _;
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(dir).with_context(|| format!("Cannot create {}", dir.display()))?;
    let name = path
        .file_name()
        .context("The configuration path has no file name")?;
    let temp = dir.join(format!(
        ".{}.{}.tmp",
        name.to_string_lossy(),
        std::process::id()
    ));
    let result = (|| -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temp)?;
        #[cfg(unix)]
        if let Ok(meta) = fs::metadata(path) {
            file.set_permissions(meta.permissions())?;
        }
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.with_context(|| format!("Cannot write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn load_with(path: &Path, homes: &[HomeArg]) -> Result<Config> {
        let env = synthetic_env(path.parent().unwrap());
        let source = config_source(Some(path), Path::new("unused-default.toml"));
        Config::load_from(source, &env, &Given::new(homes.to_vec(), Vec::new())?, None)
    }

    fn load(path: &Path) -> Result<Config> {
        load_with(path, &[])
    }

    /// Only a Claude account has usage resets: the key turns them off in
    /// `[claude]`, the file and the settings page alike, and is refused in
    /// every other table.
    #[test]
    fn reset_credits_apply_to_claude_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        fs::write(
            &path,
            "[claude]
reset_credits = false
",
        )
        .unwrap();
        let config = load(&path).unwrap();
        assert!(!config.queries[Provider::Claude].reset_credits);
        assert!(config.queries[Provider::Claude].enabled);
        let settings = FileSettings::parse(
            "[claude]
reset_credits = false
",
        )
        .unwrap();
        assert!(!settings.queries[Provider::Claude].reset_credits);
        for provider in Provider::ALL.into_iter().filter(|p| *p != Provider::Claude) {
            let text = format!(
                "[{}]
reset_credits = false
",
                provider.id()
            );
            fs::write(&path, &text).unwrap();
            let message = load(&path).unwrap_err().to_string();
            assert!(
                message.contains("only Claude accounts have usage resets"),
                "{message}"
            );
            assert!(FileSettings::parse(&text).is_err());
        }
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
        let config_path = tmp.path().join("config.toml");
        fs::write(
            &config_path,
            format!(
                "[claude]\nhomes = {{ main = '{}', work = '{}' }}\n",
                second.display(),
                tmp.path().join("missing").display()
            ),
        )
        .unwrap();
        let load = |homes: &[String]| {
            Config::load_from(
                config_source(Some(&config_path), Path::new("unused")),
                &env,
                &Given::new(args(homes), Vec::new()).unwrap(),
                None,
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
                ("main".into(), second),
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
    fn a_provider_asked_without_an_executable_takes_no_binary() {
        let endpoints: Vec<Provider> = Provider::ALL
            .into_iter()
            .filter(|p| p.spec().executable.is_none())
            .collect();
        assert!(endpoints.contains(&Provider::Antigravity), "{endpoints:?}");
        for provider in endpoints {
            let id = provider.id();
            let message = BinaryArg::parse(format!("{id}=/opt/synthetic").as_ref())
                .unwrap_err()
                .to_string();
            assert!(
                message.starts_with(&format!("--binary does not apply to {id}")),
                "{message}"
            );
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("config.toml");
            let text = format!("[{id}]\nbinary = '/opt/synthetic'\n");
            fs::write(&path, &text).unwrap();
            for message in [
                format!("{:#}", load(&path).unwrap_err()),
                format!("{:#}", FileSettings::parse(&text).unwrap_err()),
            ] {
                assert!(
                    message.contains(&format!("binary in [{id}] does not apply to {id}")),
                    "{message}"
                );
            }
            // Its switch is read like any provider's.
            fs::write(&path, format!("[{id}]\nusage = false\n")).unwrap();
            let config = load(&path).unwrap();
            assert!(!config.queries[provider].enabled, "{id}");
            assert!(
                config
                    .queries
                    .iter()
                    .all(|(p, q)| p == provider || q.enabled)
            );
        }
        // So are Antigravity's homes.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        fs::write(
            &path,
            "[antigravity]\nhomes = { work = '/srv/synthetic/work' }\n",
        )
        .unwrap();
        assert_eq!(
            load(&path).unwrap().homes[Provider::Antigravity][0].label,
            "work"
        );
        let home = HomeArg::parse("antigravity:other=/srv/synthetic/other".as_ref()).unwrap();
        assert_eq!(home.provider, Provider::Antigravity);
    }

    /// Every Cursor home would show the one sign-in of the user again.
    #[test]
    fn cursor_takes_no_home_besides_its_own() {
        let message = HomeArg::parse("cursor:work=/srv/synthetic/work".as_ref())
            .unwrap_err()
            .to_string();
        assert!(
            message.starts_with("--home does not apply to cursor") && message.contains("~/.cursor"),
            "{message}"
        );
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let text = "[cursor]\nhomes = { work = '/srv/synthetic/work' }\n";
        fs::write(&path, text).unwrap();
        for message in [
            format!("{:#}", load(&path).unwrap_err()),
            format!("{:#}", FileSettings::parse(text).unwrap_err()),
        ] {
            assert!(
                message.contains("homes in [cursor] does not apply to cursor"),
                "{message}"
            );
        }
    }

    #[test]
    fn provider_tables_are_read() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let binary = tmp.path().join("bin").join("synthetic-codex");
        fs::write(
            &path,
            format!(
                "[claude]\nusage = false\n\n[codex]\nbinary = '{}'\nhomes = {{ shared = '{}' }}\n",
                binary.display(),
                tmp.path().join("shared").display()
            ),
        )
        .unwrap();
        let config = load(&path).unwrap();
        assert_eq!(
            config.queries[Provider::Claude],
            LiveQuery {
                enabled: false,
                binary: None,
                reset_credits: true,
            }
        );
        assert_eq!(
            config.queries[Provider::Codex],
            LiveQuery {
                enabled: true,
                binary: Some(binary),
                reset_credits: true,
            }
        );
        assert_eq!(config.homes[Provider::Codex][0].label, "shared");
        // With no provider table, every provider is queried with the
        // executable found on PATH.
        fs::write(&path, "").unwrap();
        assert_eq!(load(&path).unwrap().queries, PerProvider::default());
        assert!(
            PerProvider::<LiveQuery>::default()
                .values()
                .all(|q| q.enabled)
        );
    }

    #[test]
    fn a_binary_option_wins_over_the_file_and_expands_a_tilde() {
        let tmp = tempfile::tempdir().unwrap();
        let env = synthetic_env(tmp.path());
        let path = tmp.path().join("config.toml");
        fs::write(&path, "[codex]\nbinary = '/opt/file-codex'\n").unwrap();
        let load = |values: &[&str]| {
            let binaries: Vec<BinaryArg> = values
                .iter()
                .map(|v| BinaryArg::parse(v.as_ref()).unwrap())
                .collect();
            Config::load_from(
                config_source(Some(&path), Path::new("unused")),
                &env,
                &Given::new(Vec::new(), binaries)?,
                None,
            )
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
        let config = Config::load_from(
            config_source(None, &tmp.path().join("missing.toml")),
            &env,
            &Given::new(Vec::new(), vec![binary]).unwrap(),
            None,
        )
        .unwrap();
        assert_eq!(
            config.queries[Provider::Codex].binary,
            Some(env.user_home.join(not_utf8("codex-")))
        );
    }

    #[test]
    fn an_unknown_key_is_refused_by_name() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        for (text, key) in [
            ("[usage]\nclaude_binary = '/opt/claude'\n", "claude_binary"),
            ("[usage]\ncodex_binary = '/opt/codex'\n", "codex_binary"),
            ("[claude]\nhome = '~/.claude'\n", "home"),
            ("[codex]\nbinaries = '/opt/codex'\n", "binaries"),
            ("[gemini]\nusage = false\n", "gemini"),
            ("interval_second = 1\n", "interval_second"),
        ] {
            fs::write(&path, text).unwrap();
            let message = format!("{:#}", load(&path).unwrap_err());
            assert!(
                message.contains(&format!("unknown field `{key}`")),
                "{text}: {message}"
            );
            let message = format!("{:#}", FileSettings::parse(text).unwrap_err());
            assert!(
                message.contains(&format!("unknown field `{key}`")),
                "{text}: {message}"
            );
        }
        // A provider table is a table.
        fs::write(&path, "claude = 1\n").unwrap();
        assert!(load(&path).is_err());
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
        let config = tmp.path().join("config.toml");
        fs::write(&config, "").unwrap();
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
        let loaded = load_with(&config, &args(&values)).unwrap();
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

    #[test]
    fn usage_setting_is_kept_when_set_and_theme_is_validated() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        fs::write(&path, "theme = 'light'\n[usage]\nlive = true\n").unwrap();
        let config = load(&path).unwrap();
        assert_eq!(config.live_usage, Some(true));
        assert_eq!(config.theme, "light");
        assert!(!config.keychain);
        fs::write(&path, "[usage]\nlive = false\nkeychain = true\n").unwrap();
        let config = load(&path).unwrap();
        assert_eq!(config.live_usage, Some(false));
        assert!(config.keychain);
        fs::write(&path, "").unwrap();
        let config = load(&path).unwrap();
        assert_eq!(config.live_usage, None);
        assert!(!config.keychain);
        assert!(!config.live_usage_for(false));
        assert!(config.live_usage_for(true));
        fs::write(&path, "theme = 'unknown'\n").unwrap();
        assert!(load(&path).is_err());
    }

    fn layout_of(text: &str) -> Result<LayoutSettings> {
        let file: FileConfig = toml::from_str(text)?;
        layout_settings(file.panes, file.layout)
    }

    #[test]
    fn panes_and_layout_default_to_the_plan() {
        let layout = layout_of("").unwrap();
        assert_eq!(layout, LayoutSettings::default());
        assert_eq!(
            layout.order.map(Pane::name),
            ["plan", "agents", "details", "events", "helpers", "coverage"]
        );
        assert_eq!(
            layout.priority.map(Pane::name),
            ["agents", "plan", "events", "details", "helpers", "coverage"]
        );
        let shown: Vec<_> = Pane::ALL
            .into_iter()
            .filter(|&pane| layout.panes.shown(pane))
            .map(Pane::name)
            .collect();
        assert_eq!(shown, ["plan", "agents", "events"]);
        assert_eq!(
            (layout.two_columns_width, layout.three_columns_width),
            (150, 240)
        );
        assert!(layout.stack_helpers_coverage);
        assert_eq!(layout.spacing, 1);
    }

    #[test]
    fn panes_and_layout_keys_are_read() {
        let layout = layout_of(
            "[panes]\nagents = true\nplan = false\nevents = false\nhelpers = true\ncoverage = true\n\
             [layout]\norder = ['agents', 'events', 'helpers', 'coverage', 'details', 'plan']\n\
             priority = ['plan', 'agents', 'coverage', 'helpers', 'events', 'details']\n\
             two_columns_width = 120\nthree_columns_width = 120\nstack_helpers_coverage = false\n\
             spacing = 2\n",
        )
        .unwrap();
        assert_eq!(
            layout.panes,
            Panes {
                plan: false,
                events: false,
                helpers: true,
                coverage: true,
            }
        );
        assert_eq!(layout.spacing, 2);
        // DETAILS follows the selection and has no switch.
        assert!(!layout.panes.shown(Pane::Details));
        let mut panes = layout.panes;
        panes.set(Pane::Details, true);
        assert_eq!(panes, layout.panes);
        assert_eq!(layout.order[0], Pane::Agents);
        assert_eq!(layout.order[5], Pane::Plan);
        assert_eq!(layout.priority[0], Pane::Plan);
        assert_eq!(layout.priority[5], Pane::Details);
        assert_eq!(
            (layout.two_columns_width, layout.three_columns_width),
            (120, 120)
        );
        assert!(!layout.stack_helpers_coverage);
    }

    #[test]
    fn layout_errors_name_the_key() {
        for (text, key) in [
            ("[panes]\nagents = false\n", "panes.agents"),
            ("[layout]\norder = ['plan', 'agents']\n", "layout.order"),
            (
                "[layout]\norder = ['plan', 'agents', 'details', 'events', 'helpers', 'helpers']\n",
                "layout.order",
            ),
            (
                "[layout]\npriority = ['plan', 'agents', 'details', 'events', 'helpers', 'usage']\n",
                "layout.priority",
            ),
            (
                "[layout]\npriority = ['plan', 'agents', 'details', 'events', 'helpers', 'coverage', 'plan']\n",
                "layout.priority",
            ),
            (
                "[layout]\ntwo_columns_width = 0\n",
                "layout.two_columns_width",
            ),
            (
                "[layout]\nthree_columns_width = 70000\n",
                "layout.three_columns_width",
            ),
            (
                "[layout]\ntwo_columns_width = 200\nthree_columns_width = 160\n",
                "layout.two_columns_width",
            ),
            ("[layout]\nspacing = 3\n", "layout.spacing"),
            ("[layout]\nspacing = -1\n", "layout.spacing"),
        ] {
            let error = layout_of(text).unwrap_err().to_string();
            assert!(error.contains(key), "{text}: {error}");
        }
        for spacing in 0..=2u8 {
            let layout = layout_of(&format!("[layout]\nspacing = {spacing}\n")).unwrap();
            assert_eq!(layout.spacing, spacing);
        }
        // Unknown keys are errors in [panes] and [layout] too. DETAILS has no
        // switch: it follows the selection.
        assert!(layout_of("[panes]\ndetails = true\n").is_err());
        assert!(layout_of("[layout]\nspacing = 1.5\n").is_err());
        assert!(layout_of("[panes]\nevent = true\n").is_err());
        assert!(layout_of("[layout]\ncolumns = 2\n").is_err());
        assert!(layout_of("[layout]\nstack_helpers_coverage = 'yes'\n").is_err());
    }

    const COMMENTED: &str = "\
# Synthetic settings
theme = 'light' # the palette

# Panes shown at start
[panes]
helpers = true  # handy

[layout]
# kept longest first
priority = [
    'agents',
    'plan',
    'events',
    'details',
    'helpers',
    'coverage',
]
two_columns_width = 120

[codex]
homes = { work = '~/.codex-synthetic' }
";

    fn set(text: &str, key: &str, value: SettingValue) -> String {
        edit_config_text(text, key, Some(&value)).unwrap()
    }

    #[test]
    fn edits_set_replace_and_remove_one_key_and_keep_the_rest() {
        use SettingValue::*;
        // An empty file gets the key, in its table.
        assert_eq!(set("", "theme", Text("dark".into())), "theme = \"dark\"\n");
        assert_eq!(
            set("", "layout.two_columns_width", Integer(160)),
            "[layout]\ntwo_columns_width = 160\n"
        );

        // Replacing keeps the trailing comment and every other line.
        let text = set(COMMENTED, "theme", Text("dark".into()));
        assert_eq!(
            text,
            COMMENTED.replace("theme = 'light' #", "theme = \"dark\" #")
        );
        let text = set(COMMENTED, "panes.helpers", Bool(false));
        assert_eq!(
            text,
            COMMENTED.replace("helpers = true  #", "helpers = false  #")
        );

        // A reordered list keeps its multi-line layout.
        let order = ["plan", "agents", "events", "details", "coverage", "helpers"];
        let text = set(
            COMMENTED,
            "layout.priority",
            List(order.map(String::from).to_vec()),
        );
        assert!(
            text.contains(
                "priority = [\n    \"plan\",\n    \"agents\",\n    \"events\",\n    \"details\",\n    \"coverage\",\n    \"helpers\",\n]"
            ),
            "{text}"
        );
        assert!(text.contains("# kept longest first\npriority"), "{text}");

        // A new key goes to the end of its table; a new table to the end.
        let text = set(COMMENTED, "layout.three_columns_width", Integer(300));
        assert!(
            text.contains("two_columns_width = 120\nthree_columns_width = 300\n"),
            "{text}"
        );
        let text = set(COMMENTED, "usage.live", Bool(false));
        assert!(text.starts_with(COMMENTED), "{text}");
        assert!(text.ends_with("[usage]\nlive = false\n"), "{text}");
        let text = set(COMMENTED, "interval_seconds", Float(2.0));
        assert!(text.contains("interval_seconds = 2\n"), "{text}");
        let text = set(COMMENTED, "interval_seconds", Float(0.75));
        assert!(text.contains("interval_seconds = 0.75\n"), "{text}");
        // Root keys stay above the first table.
        assert!(
            text.find("interval_seconds").unwrap() < text.find("[panes]").unwrap(),
            "{text}"
        );

        // Removing a key takes its own comment lines along and nothing else.
        let text = edit_config_text(COMMENTED, "layout.priority", None).unwrap();
        assert_eq!(
            text,
            COMMENTED.replace(
                "# kept longest first\npriority = [\n    'agents',\n    'plan',\n    'events',\n    'details',\n    'helpers',\n    'coverage',\n]\n",
                ""
            )
        );
        // Removing what is not there changes nothing, and creates no table.
        assert_eq!(
            edit_config_text(COMMENTED, "claude.binary", None).unwrap(),
            COMMENTED
        );
        assert_eq!(edit_config_text("", "layout.order", None).unwrap(), "");
    }

    #[test]
    fn removing_a_key_keeps_comments_that_are_not_about_it() {
        let remove = |text: &str, key: &str| edit_config_text(text, key, None).unwrap();
        // A file header above the first key stays, with the next key.
        assert_eq!(
            remove(
                "# Synthetic header\n# second line\n\ntheme = 'dark'\ninterval_seconds = 2\n",
                "theme"
            ),
            "# Synthetic header\n# second line\n\ninterval_seconds = 2\n"
        );
        // Also when no key follows: it goes above the next table header.
        assert_eq!(
            remove(
                "# Synthetic header\n\ntheme = 'dark'\n\n[panes]\nplan = true\n",
                "theme"
            ),
            "# Synthetic header\n\n[panes]\nplan = true\n"
        );
        // A comment block apart from the key by a blank line stays, the
        // comment touching the key goes.
        assert_eq!(
            remove(
                "[panes]\nhelpers = true\n\n# Note about events\n# more\n\n# events\nevents = true\nplan = true\n",
                "panes.events"
            ),
            "[panes]\nhelpers = true\n\n# Note about events\n# more\n\nplan = true\n"
        );
        // At the end of the file it becomes the file's last lines.
        assert_eq!(
            remove(
                "[panes]\nhelpers = true\n\n# Note about events\n# more\n\nevents = true\n",
                "panes.events"
            ),
            "[panes]\nhelpers = true\n\n# Note about events\n# more\n"
        );
        // A table's last key gives them to the next table.
        assert_eq!(
            remove(
                "[panes]\n# about panes\n\nhelpers = true\n[layout]\ntwo_columns_width = 160\n",
                "panes.helpers"
            ),
            "[panes]\n# about panes\n\n[layout]\ntwo_columns_width = 160\n"
        );
        // Blank lines alone are not kept.
        assert_eq!(
            remove(
                "theme = 'dark'\n\n# about it\ninterval_seconds = 2\n",
                "interval_seconds"
            ),
            "theme = 'dark'\n"
        );
    }

    #[test]
    fn edits_that_would_not_load_return_the_loader_error() {
        use SettingValue::*;
        for (text, key, value, error) in [
            ("", "theme", Text("pink".into()), "theme must be"),
            ("", "interval_seconds", Float(0.1), "interval must be"),
            (
                "",
                "layout.two_columns_width",
                Integer(300),
                "layout.two_columns_width (300)",
            ),
            (
                "",
                "layout.three_columns_width",
                Integer(5000),
                "layout.three_columns_width must be between",
            ),
            (
                "",
                "layout.spacing",
                Integer(5),
                "layout.spacing must be 0, 1 or 2, not 5",
            ),
            (
                "",
                "layout.order",
                List(vec!["plan".into(), "plan".into()]),
                "layout.order lists plan more than once",
            ),
            ("theme = ", "theme", Text("dark".into()), "Invalid"),
            (
                "[layout]\ncolumns = 2\n",
                "theme",
                Text("dark".into()),
                "Invalid",
            ),
            (
                "usage = 1\n",
                "usage.live",
                Bool(true),
                "usage is not a table",
            ),
        ] {
            let message = format!(
                "{:#}",
                edit_config_text(text, key, Some(&value)).unwrap_err()
            );
            assert!(message.contains(error), "{key}: {message}");
        }
        let large = format!("# {}\n", "x".repeat(CONFIG_MAX_BYTES));
        assert!(edit_config_text(&large, "theme", None).is_err());
    }

    #[test]
    fn every_setting_round_trips_through_the_loader() {
        use SettingValue::*;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let binary = tmp.path().join("bin").join("synthetic-claude");
        let names = |panes: [&str; 6]| List(panes.map(String::from).to_vec());
        let order = ["agents", "events", "helpers", "coverage", "details", "plan"];
        let priority = ["plan", "agents", "coverage", "helpers", "events", "details"];
        let edits = [
            ("theme", Text("ansi".into())),
            ("interval_seconds", Float(2.5)),
            ("panes.plan", Bool(false)),
            ("panes.events", Bool(false)),
            ("panes.helpers", Bool(false)),
            ("panes.coverage", Bool(true)),
            ("layout.order", names(order)),
            ("layout.priority", names(priority)),
            ("layout.three_columns_width", Integer(400)),
            ("layout.two_columns_width", Integer(200)),
            ("layout.stack_helpers_coverage", Bool(false)),
            ("layout.spacing", Integer(2)),
            ("usage.live", Bool(false)),
            ("claude.usage", Bool(false)),
            ("claude.binary", Text(binary.display().to_string())),
            ("codex.binary", Text("~/synthetic-codex".into())),
        ];
        let mut text = COMMENTED.to_owned();
        for (key, value) in &edits {
            text = edit_config_text(&text, key, Some(value)).unwrap();
            fs::write(&path, &text).unwrap();
            load(&path).unwrap_or_else(|e| panic!("{key}: {e:#}\n{text}"));
        }
        assert!(text.starts_with("# Synthetic settings\n"), "{text}");
        assert!(text.contains("# Panes shown at start\n[panes]"), "{text}");
        let config = load(&path).unwrap();
        assert_eq!(config.theme, "ansi");
        assert_eq!(config.interval, Duration::from_millis(2500));
        let layout = &config.layout;
        assert_eq!(
            layout.panes,
            Panes {
                plan: false,
                events: false,
                helpers: false,
                coverage: true,
            }
        );
        assert_eq!(layout.order.map(Pane::name), order);
        assert_eq!(layout.priority.map(Pane::name), priority);
        assert_eq!(
            (layout.two_columns_width, layout.three_columns_width),
            (200, 400)
        );
        assert!(!layout.stack_helpers_coverage);
        assert_eq!(layout.spacing, 2);
        assert_eq!(config.live_usage, Some(false));
        assert_eq!(
            config.queries[Provider::Claude],
            LiveQuery {
                enabled: false,
                binary: Some(binary),
                reset_credits: true,
            }
        );
        assert!(config.queries[Provider::Codex].enabled);
        assert!(
            config.queries[Provider::Codex]
                .binary
                .as_ref()
                .is_some_and(|path| path.ends_with("synthetic-codex"))
        );
        assert_eq!(config.file.text, text);
        assert_eq!(config.file.origin, ConfigOrigin::Explicit);

        // Removing every key returns each setting to its default.
        for (key, _) in &edits {
            text = edit_config_text(&text, key, None).unwrap();
        }
        fs::write(&path, &text).unwrap();
        let config = load(&path).unwrap();
        assert_eq!(config.theme, "auto");
        assert_eq!(config.layout, LayoutSettings::default());
        assert_eq!(config.live_usage, None);
        assert_eq!(config.queries, PerProvider::default());
        assert!(
            text.contains("homes = { work = '~/.codex-synthetic' }"),
            "{text}"
        );
    }

    #[test]
    fn saves_create_the_directory_and_write_atomically() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("home").join(".ttam");
        let path = dir.join("config.toml");
        // A reset without a file writes nothing.
        let saved = save_setting(&path, "theme", None).unwrap();
        assert!(!saved.exists && !path.exists());
        let saved = save_setting(&path, "panes.helpers", Some(&SettingValue::Bool(true))).unwrap();
        assert!(saved.exists);
        assert_eq!(fs::read_to_string(&path).unwrap(), saved.text);
        assert_eq!(saved.text, "[panes]\nhelpers = true\n");
        let saved = save_setting(&path, "theme", Some(&SettingValue::Text("dark".into()))).unwrap();
        assert!(saved.exists);
        assert_eq!(saved.text, "theme = \"dark\"\n[panes]\nhelpers = true\n");
        // Only the file is left: no temporary file.
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["config.toml"]);
        let config = load(&path).unwrap();
        assert_eq!(config.theme, "dark");
        assert!(config.layout.panes.helpers);
    }

    #[test]
    fn saves_apply_the_change_to_a_file_changed_on_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let edited = "theme = 'light'\n# added by hand\n[panes]\nhelpers = true\n";
        fs::write(&path, edited).unwrap();
        let saved = save_setting(
            &path,
            "layout.two_columns_width",
            Some(&SettingValue::Integer(160)),
        )
        .unwrap();
        assert_eq!(saved.text, fs::read_to_string(&path).unwrap());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("{edited}\n[layout]\ntwo_columns_width = 160\n")
        );

        // A file that no longer parses, or is too large, is left alone.
        for broken in [
            "theme = [\n".to_owned(),
            "[layout]\nthree_columns_width = 100\n".to_owned(),
            format!("# {}\n", "x".repeat(CONFIG_MAX_BYTES)),
        ] {
            fs::write(&path, &broken).unwrap();
            let error =
                save_setting(&path, "theme", Some(&SettingValue::Text("dark".into()))).unwrap_err();
            assert!(!format!("{error:#}").is_empty());
            assert_eq!(fs::read_to_string(&path).unwrap(), broken);
        }
    }

    #[test]
    fn config_flag_wins_over_the_default_file() {
        let tmp = tempfile::tempdir().unwrap();
        let default = tmp.path().join("home").join(".ttam").join("config.toml");
        let explicit = tmp.path().join("explicit.toml");

        // The default does not exist: nothing is read and saves go to it.
        let source = config_source(None, &default);
        assert_eq!(source.read, None);
        assert_eq!(source.save, default);
        assert_eq!(source.origin, ConfigOrigin::Default);

        // The default file is read once it exists.
        fs::create_dir_all(default.parent().unwrap()).unwrap();
        fs::write(&default, "theme = 'dark'\n[panes]\nhelpers = true\n").unwrap();
        let source = config_source(None, &default);
        assert_eq!(source.read.as_deref(), Some(default.as_path()));
        let config =
            Config::load_from(source, &synthetic_env(tmp.path()), &Given::default(), None).unwrap();
        assert_eq!(config.theme, "dark");
        assert!(config.layout.panes.helpers);
        assert_eq!(config.loaded_from.as_deref(), Some(default.as_path()));
        assert_eq!(config.save_path.as_deref(), Some(default.as_path()));
        assert_eq!(config.file.origin, ConfigOrigin::Default);
        assert_eq!(
            config.file.text,
            "theme = 'dark'\n[panes]\nhelpers = true\n"
        );

        // --config wins over the default, and must exist.
        let source = config_source(Some(&explicit), &default);
        assert_eq!(source.read.as_deref(), Some(explicit.as_path()));
        assert_eq!(source.save, explicit);
        assert_eq!(source.origin, ConfigOrigin::Explicit);
        assert!(
            Config::load_from(source, &synthetic_env(tmp.path()), &Given::default(), None).is_err()
        );
    }
}
