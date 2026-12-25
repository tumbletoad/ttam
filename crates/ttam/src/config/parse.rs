use super::{LayoutSettings, Panes, SPACING};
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
    // Discard retired placement rules without accepting typos in other keys.
    // In particular, a saved list must never depend on today's set of panes.
    #[serde(rename = "order")]
    _order: Option<serde::de::IgnoredAny>,
    #[serde(rename = "priority")]
    _priority: Option<serde::de::IgnoredAny>,
    #[serde(rename = "two_columns_width")]
    _two_columns_width: Option<serde::de::IgnoredAny>,
    #[serde(rename = "three_columns_width")]
    _three_columns_width: Option<serde::de::IgnoredAny>,
    #[serde(rename = "stack_helpers_coverage")]
    _stack_helpers_coverage: Option<serde::de::IgnoredAny>,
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

fn layout_settings(panes: PanesConfig, layout: LayoutConfig) -> Result<LayoutSettings> {
    let defaults = LayoutSettings::default();
    if panes.agents == Some(false) {
        bail!("panes.agents cannot be false: the agents pane is always shown");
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
        spacing,
    })
}
