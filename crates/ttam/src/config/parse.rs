use super::{COLUMN_WIDTHS, LayoutSettings, Pane, Panes, SPACING};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::{collections::BTreeMap, path::PathBuf};
use ttam_core::model::{PerProvider, Provider};
use ttam_core::settings::{ProviderTable, Written};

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
    resources: Option<bool>,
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

/// A file's text, checked as far as it can be without the machine: the
/// views' settings resolved, collection's as written.
pub(super) struct Parsed {
    pub(super) theme: Option<String>,
    pub(super) bell: bool,
    pub(super) layout: LayoutSettings,
    pub(super) written: Written,
}

pub(super) fn parse_file(text: &str) -> Result<Parsed> {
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

const PANE_NAMES: &str = "plan, agents, details, events, resources, helpers and coverage";

/// A permutation of the panes.
fn pane_list(key: &str, names: &[String]) -> Result<[Pane; Pane::ALL.len()]> {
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
            resources: panes.resources.unwrap_or(shown.resources),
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
