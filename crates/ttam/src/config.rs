use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};
use ttam_core::model::{PerProvider, Provider};
use ttam_core::settings::{self, Env, Given, LiveQuery, ProviderTable, Settings, Written};

/// The settings file and the views' settings, around what collection reads.
#[derive(Debug, Clone)]
pub struct Config {
    pub settings: Settings,
    pub theme: String,
    /// Whether the live view rings the terminal's bell when a session starts
    /// to wait for you or fails.
    pub bell: bool,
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
/// The file's top level. Each provider has a table named after its ID, so a
/// new provider adds no key names; serde's derive cannot take a key set built
/// from [`Provider::ALL`], hence the hand-written [`Deserialize`].
#[derive(Debug, Default)]
struct FileConfig {
    providers: PerProvider<ProviderConfig>,
    interval_seconds: Option<f64>,
    theme: Option<String>,
    bell: Option<bool>,
    usage: UsageConfig,
    panes: PanesConfig,
    layout: LayoutConfig,
}

/// A top-level key.
enum Key {
    Interval,
    Theme,
    Bell,
    Usage,
    Panes,
    Layout,
    Provider(Provider),
}

const SETTING_KEYS: [&str; 6] = [
    "interval_seconds",
    "theme",
    "bell",
    "usage",
    "panes",
    "layout",
];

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
                    "bell" => Key::Bell,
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
                        Key::Bell => file.bell = Some(map.next_value()?),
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
    requests: Option<bool>,
    programs: Option<bool>,
}
/// A provider's table, `[<id>]`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderConfig {
    #[serde(default)]
    homes: BTreeMap<String, PathBuf>,
    binary: Option<PathBuf>,
    usage: Option<bool>,
    requests: Option<bool>,
    programs: Option<bool>,
}

impl From<ProviderConfig> for ProviderTable {
    fn from(table: ProviderConfig) -> Self {
        Self {
            homes: table.homes,
            binary: table.binary,
            usage: table.usage,
            requests: table.requests,
            programs: table.programs,
        }
    }
}

/// `~/.ttam/config.toml`.
pub fn default_config_path() -> Result<PathBuf> {
    Ok(settings::user_home()?.join(".ttam").join("config.toml"))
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

/// A file's text, checked as far as it can be without the machine: the
/// views' settings resolved, collection's as written.
struct Parsed {
    theme: Option<String>,
    bell: bool,
    layout: LayoutSettings,
    written: Written,
}

fn parse_file(text: &str) -> Result<Parsed> {
    let file: FileConfig = toml::from_str(text).context("Invalid TTAM configuration")?;
    let layout = layout_settings(file.panes, file.layout)?;
    if let Some(theme) = &file.theme {
        check_theme(theme)?;
    }
    Ok(Parsed {
        theme: file.theme,
        bell: file.bell.unwrap_or(false),
        layout,
        written: Written {
            interval_seconds: file.interval_seconds,
            live_usage: file.usage.live,
            keychain: file.usage.keychain,
            requests: file.usage.requests,
            programs: file.usage.programs,
            providers: file.providers.map(|_, table| table.into()),
        },
    })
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
    /// `settings` with the views' defaults, from no file and saved nowhere.
    pub fn unsaved(settings: Settings) -> Self {
        Self {
            settings,
            theme: "auto".into(),
            bell: false,
            layout: LayoutSettings::default(),
            loaded_from: None,
            save_path: None,
            file: ConfigFile::default(),
        }
    }
    /// Load the configuration with the `--home` and `--binary` values
    /// `given`.
    pub fn load(file: Option<&Path>, given: &Given, seconds: Option<f64>) -> Result<Self> {
        ttam_core::watch::reading(ttam_core::watch::Subject::Config, || {
            let source = config_source(file, &default_config_path()?);
            Self::load_from(source, &Env::current()?, given, seconds)
        })
    }
    fn load_from(source: Source, env: &Env, given: &Given, seconds: Option<f64>) -> Result<Self> {
        let text = match &source.read {
            Some(path) => read_text(path)?,
            None => String::new(),
        };
        let Parsed {
            theme,
            bell,
            layout,
            written,
        } = parse_file(&text)?;
        // The app reads the macOS keychain unless told not to. The core
        // leaves that choice to the program that hosts it.
        let keychain = written.keychain.unwrap_or(cfg!(target_os = "macos"));
        let mut settings = Settings::resolve(written, given, seconds, env)?;
        settings.keychain = keychain;
        Ok(Self {
            settings,
            theme: theme.unwrap_or_else(|| "auto".into()),
            bell,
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
    pub bell: bool,
    pub interval_seconds: Option<f64>,
    pub layout: LayoutSettings,
    pub live_usage: Option<bool>,
    pub keychain: Option<bool>,
    pub requests: Option<bool>,
    pub programs: Option<bool>,
    /// Each binary as written, not expanded, and each provider's own
    /// `requests` and `programs` without those of `[usage]`.
    pub queries: PerProvider<LiveQuery>,
    pub homes: PerProvider<Vec<(String, PathBuf)>>,
}

impl FileSettings {
    /// Parse a configuration file's text and check it as the loader does.
    pub fn parse(text: &str) -> Result<Self> {
        if text.len() > CONFIG_MAX_BYTES {
            bail!(TOO_LARGE);
        }
        let Parsed {
            theme,
            bell,
            layout,
            written,
        } = parse_file(text)?;
        if let Some(seconds) = written.interval_seconds {
            settings::interval(seconds)?;
        }
        let mut homes = PerProvider::<Vec<(String, PathBuf)>>::default();
        let mut queries = PerProvider::<LiveQuery>::default();
        for (provider, table) in written.providers {
            table.check(provider)?;
            queries[provider] = table.query();
            homes[provider] = table.homes.into_iter().collect();
        }
        Ok(Self {
            queries,
            theme,
            bell,
            interval_seconds: written.interval_seconds,
            layout,
            live_usage: written.live_usage,
            keychain: written.keychain,
            requests: written.requests,
            programs: written.programs,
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
/// the new text and checked values. `key` is the dotted path, for example
/// `layout.two_columns_width`. Comments, key order and formatting elsewhere
/// are kept. A missing table is created. A removed key takes the comment
/// lines directly above it along. Comments further up, apart from it by a
/// blank line, stay in the file. The result is checked with the loader's
/// rules, and their error is returned when it would not load.
pub fn edit_config_text(
    text: &str,
    key: &str,
    value: Option<&SettingValue>,
) -> Result<(String, FileSettings)> {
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
    let mut removed = false;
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
                removed = table.remove(name).is_some();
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
    if value.is_none() && !removed {
        return Ok((text.to_owned(), FileSettings::parse(text)?));
    }
    let new = doc.to_string();
    let values = FileSettings::parse(&new)?;
    // toml_edit ends each line with `\n`, and the file's first line says how it ends its own. A
    // line end within a string is part of a setting, which stays as it is.
    if text
        .split_once('\n')
        .is_some_and(|(first, _)| first.ends_with('\r'))
    {
        let windows = new.replace("\r\n", "\n").replace('\n', "\r\n");
        if FileSettings::parse(&windows)? == values {
            return Ok((windows, values));
        }
    }
    Ok((new, values))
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
    /// Settings already checked before the write.
    pub values: FileSettings,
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
    let (text, values) = edit_config_text(&current, key, value)?;
    let write = text != current;
    if write {
        write_atomically(&target, &text)?;
    }
    Ok(Saved {
        text,
        values,
        exists: !missing || write,
    })
}

fn write_atomically(path: &Path, text: &str) -> Result<()> {
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(dir).with_context(|| format!("Cannot create {}", dir.display()))?;
    let id = getrandom::u64().context("Cannot name the temporary settings file")?;
    let temp = dir.join(format!(".ttam-{id:016x}.tmp"));
    replace_via(path, &temp, text).with_context(|| format!("Cannot write {}", path.display()))
}

fn replace_via(path: &Path, temp: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    // Only a file we created is ours to remove on failure.
    let mut file = options.write(true).create_new(true).open(temp)?;
    let result = (|| {
        #[cfg(unix)]
        if let Ok(meta) = fs::metadata(path) {
            file.set_permissions(meta.permissions())?;
        }
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use ttam_core::settings::{BinaryArg, HomeArg};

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

    fn load(path: &Path) -> Result<Config> {
        let env = synthetic_env(path.parent().unwrap());
        let source = config_source(Some(path), Path::new("unused-default.toml"));
        Config::load_from(source, &env, &Given::default(), None)
    }

    /// `requests` and `programs` in `[usage]` turn a kind of route off for
    /// every provider, and in `[claude]` for Claude alone, the file and the
    /// settings page alike. Every other provider is asked one way, and its
    /// table refuses them with what turns that way off.
    #[test]
    fn requests_and_programs_turn_routes_off_in_usage_and_in_claude_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let kinds = |config: &Config, provider: Provider| {
            let query = &config.settings.queries[provider];
            (query.requests, query.programs)
        };
        fs::write(
            &path,
            "[usage]\nprograms = false\n\n[claude]\nrequests = false\n",
        )
        .unwrap();
        let config = load(&path).unwrap();
        assert_eq!(kinds(&config, Provider::Claude), (false, false));
        assert_eq!(kinds(&config, Provider::Grok), (true, false));
        assert_eq!(
            (config.settings.requests, config.settings.programs),
            (true, false)
        );
        let settings = FileSettings::parse("[claude]\nprograms = false\n").unwrap();
        let claude = &settings.queries[Provider::Claude];
        assert_eq!((claude.requests, claude.programs), (true, false));
        for (provider, key, remedy) in [
            (
                Provider::Codex,
                "programs",
                "asked only by codex app-server, which usage = false in [codex] turns off",
            ),
            (
                Provider::Codex,
                "requests",
                "asked only by codex app-server, which usage = false in [codex] turns off",
            ),
            (
                Provider::Cursor,
                "requests",
                "asked only by TTAM's own request, which usage = false in [cursor] turns off",
            ),
            (
                Provider::Grok,
                "programs",
                "asked only by TTAM's own request, which usage = false in [grok] turns off",
            ),
            (
                Provider::Antigravity,
                "programs",
                "programs = false in [usage] keeps agy models from renewing an expired sign-in",
            ),
        ] {
            let text = format!("[{}]\n{key} = false\n", provider.id());
            fs::write(&path, &text).unwrap();
            let message = load(&path).unwrap_err().to_string();
            assert!(message.contains(remedy), "{message}");
            assert!(FileSettings::parse(&text).is_err());
        }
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
            assert!(!config.settings.queries[provider].enabled, "{id}");
            assert!(
                config
                    .settings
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
            load(&path).unwrap().settings.homes[Provider::Antigravity][0].label,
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
            config.settings.queries[Provider::Claude],
            LiveQuery {
                enabled: false,
                binary: None,
                requests: true,
                programs: true,
            }
        );
        assert_eq!(
            config.settings.queries[Provider::Codex],
            LiveQuery {
                enabled: true,
                binary: Some(binary),
                requests: true,
                programs: true,
            }
        );
        assert_eq!(config.settings.homes[Provider::Codex][0].label, "shared");
        // With no provider table, every provider is queried with the
        // executable found on PATH.
        fs::write(&path, "").unwrap();
        assert_eq!(
            load(&path).unwrap().settings.queries,
            PerProvider::default()
        );
        assert!(
            PerProvider::<LiveQuery>::default()
                .values()
                .all(|q| q.enabled)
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
    fn usage_setting_is_kept_when_set_and_theme_is_validated() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        fs::write(
            &path,
            "theme = 'light'\nbell = true\n[usage]\nlive = true\n",
        )
        .unwrap();
        let config = load(&path).unwrap();
        assert_eq!(config.settings.live_usage, Some(true));
        assert_eq!(config.theme, "light");
        assert!(config.bell);
        assert_eq!(config.settings.keychain, cfg!(target_os = "macos"));
        fs::write(&path, "[usage]\nlive = false\nkeychain = true\n").unwrap();
        let config = load(&path).unwrap();
        assert_eq!(config.settings.live_usage, Some(false));
        assert!(config.settings.keychain);
        fs::write(&path, "[usage]\nkeychain = false\n").unwrap();
        assert!(!load(&path).unwrap().settings.keychain);
        fs::write(&path, "").unwrap();
        let config = load(&path).unwrap();
        assert_eq!(config.settings.live_usage, None);
        assert!(!config.bell);
        assert_eq!(config.settings.keychain, cfg!(target_os = "macos"));
        assert!(!config.settings.live_usage_for(false));
        assert!(config.settings.live_usage_for(true));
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
        edit_config_text(text, key, Some(&value)).unwrap().0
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
        let (text, _) = edit_config_text(COMMENTED, "layout.priority", None).unwrap();
        assert_eq!(
            text,
            COMMENTED.replace(
                "# kept longest first\npriority = [\n    'agents',\n    'plan',\n    'events',\n    'details',\n    'helpers',\n    'coverage',\n]\n",
                ""
            )
        );
        // Removing what is not there changes nothing, and creates no table.
        for text in [COMMENTED, COMMENTED.trim_end(), ""] {
            for key in ["claude.binary", "layout.order"] {
                assert_eq!(edit_config_text(text, key, None).unwrap().0, text);
            }
        }
    }

    #[test]
    fn a_file_with_windows_line_ends_keeps_them() {
        use SettingValue::*;
        let windows = |text: &str| text.replace('\n', "\r\n");
        let order = ["plan", "agents", "events", "details", "coverage", "helpers"];
        for (key, value) in [
            ("theme", Some(Text("dark".into()))),
            (
                "layout.priority",
                Some(List(order.map(String::from).to_vec())),
            ),
            ("usage.live", Some(Bool(false))),
            ("layout.priority", None),
        ] {
            let edit = |text: &str| edit_config_text(text, key, value.as_ref()).unwrap().0;
            assert_eq!(
                edit(&windows(COMMENTED)),
                windows(&edit(COMMENTED)),
                "{key}"
            );
        }
    }

    #[test]
    fn a_line_end_within_another_setting_stays() {
        for (end, within) in [("\r\n", "\n"), ("\r\n", "\r\n"), ("\n", "\r\n")] {
            let text = format!("[claude]{end}binary = '''/synthetic/one{within}two'''{end}");
            let binary = Some(PathBuf::from(format!("/synthetic/one{within}two")));
            for value in [Some(SettingValue::Bool(true)), None] {
                let (text, values) = edit_config_text(&text, "bell", value.as_ref()).unwrap();
                if end == within {
                    let lines = text.matches('\n').count();
                    assert_eq!(lines, text.matches("\r\n").count(), "{text:?}");
                }
                for values in [FileSettings::parse(&text).unwrap(), values] {
                    assert_eq!(values.bell, value.is_some());
                    assert_eq!(values.queries[Provider::Claude].binary, binary);
                }
            }
        }
    }

    #[test]
    fn removing_a_key_keeps_comments_that_are_not_about_it() {
        let remove = |text: &str, key: &str| edit_config_text(text, key, None).unwrap().0;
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
            (text, _) = edit_config_text(&text, key, Some(value)).unwrap();
            fs::write(&path, &text).unwrap();
            load(&path).unwrap_or_else(|e| panic!("{key}: {e:#}\n{text}"));
        }
        assert!(text.starts_with("# Synthetic settings\n"), "{text}");
        assert!(text.contains("# Panes shown at start\n[panes]"), "{text}");
        let config = load(&path).unwrap();
        assert_eq!(config.theme, "ansi");
        assert_eq!(config.settings.interval, Duration::from_millis(2500));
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
        assert_eq!(config.settings.live_usage, Some(false));
        assert_eq!(
            config.settings.queries[Provider::Claude],
            LiveQuery {
                enabled: false,
                binary: Some(binary),
                requests: true,
                programs: true,
            }
        );
        assert!(config.settings.queries[Provider::Codex].enabled);
        assert!(
            config.settings.queries[Provider::Codex]
                .binary
                .as_ref()
                .is_some_and(|path| path.ends_with("synthetic-codex"))
        );
        assert_eq!(config.file.text, text);
        assert_eq!(config.file.origin, ConfigOrigin::Explicit);

        // Removing every key returns each setting to its default.
        for (key, _) in &edits {
            (text, _) = edit_config_text(&text, key, None).unwrap();
        }
        fs::write(&path, &text).unwrap();
        let config = load(&path).unwrap();
        assert_eq!(config.theme, "auto");
        assert_eq!(config.layout, LayoutSettings::default());
        assert_eq!(config.settings.live_usage, None);
        assert_eq!(config.settings.queries, PerProvider::default());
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
        assert!(saved.values.layout.panes.helpers);
        assert_eq!(saved.values.theme.as_deref(), Some("dark"));
        assert_eq!(saved.text, "theme = \"dark\"\n[panes]\nhelpers = true\n");
        // Only the file is left: no temporary file.
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["config.toml"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
        }
        let config = load(&path).unwrap();
        assert_eq!(config.theme, "dark");
        assert!(config.layout.panes.helpers);
    }

    #[test]
    fn an_occupied_temporary_name_leaves_both_files_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let draft = tmp.path().join("draft");
        fs::write(&path, "bell = false\n").unwrap();
        fs::write(&draft, "another draft").unwrap();
        let error = replace_via(&path, &draft, "bell = true\n").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&path).unwrap(), "bell = false\n");
        assert_eq!(fs::read_to_string(&draft).unwrap(), "another draft");
    }

    #[test]
    fn a_save_works_with_a_long_config_file_name() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(format!("{}.toml", "a".repeat(248)));
        fs::write(&path, "bell = false\n").unwrap();
        save_setting(&path, "bell", Some(&SettingValue::Bool(true))).unwrap();
        assert!(load(&path).unwrap().bell);
    }

    #[test]
    fn a_failed_rename_leaves_no_temporary_file() {
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("settings");
        fs::create_dir(&folder).unwrap();
        assert!(write_atomically(&folder, "bell = true\n").is_err());
        assert!(folder.is_dir());
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn saving_through_a_link_keeps_the_link_and_the_file_mode() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("settings.toml");
        let link = tmp.path().join("config.toml");
        fs::write(&target, "bell = false\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
        symlink("settings.toml", &link).unwrap();
        save_setting(&link, "bell", Some(&SettingValue::Bool(true))).unwrap();
        assert!(link.is_symlink());
        assert!(load(&target).unwrap().bell);
        assert_eq!(
            fs::metadata(target).unwrap().permissions().mode() & 0o777,
            0o640
        );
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
    fn a_save_fills_the_file_to_its_limit_and_no_further() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        for end in ["\n", "\r\n"] {
            let room = CONFIG_MAX_BYTES - format!("bell = true{end}").len();
            let lines = format!("#{end}").repeat(room / (1 + end.len()));
            let fits = format!("{}{lines}", "#".repeat(room - lines.len()));
            fs::write(&path, &fits).unwrap();
            let save = || save_setting(&path, "bell", Some(&SettingValue::Bool(true)));
            let saved = save().unwrap();
            assert_eq!(saved.text.len(), CONFIG_MAX_BYTES);
            assert!(saved.text.split_inclusive('\n').all(|l| l.ends_with(end)));

            let over = format!("#{fits}");
            fs::write(&path, &over).unwrap();
            assert!(save().is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), over);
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
