//! The answer to `GET /api/setup`: what the page needs before its first
//! snapshot, as `Setup` in web/api.schema.json says.

use crate::config::Config;
use serde::Serialize;
use serde::ser::{SerializeMap, Serializer};
use ttam_core::machine::lines::{BUILD, Hello};
use ttam_core::model::Provider;

#[derive(Serialize)]
struct Setup<'a> {
    hello: Hello<'a>,
    demo: bool,
    interval_ms: u64,
    stale_after_ms: u64,
    quiet_after_ms: u64,
    /// The user home, which the terminal view shortens paths by.
    home: Option<String>,
    live_usage: LiveUsage,
    providers: Vec<ProviderInfo>,
    /// Whether this system can stop a process gracefully, so the page can
    /// offer a forced stop beside it.
    graceful: bool,
}

struct LiveUsage(crate::ui::LiveUsage);

impl Serialize for LiveUsage {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        struct Enabled<'a>(&'a crate::ui::LiveUsage);
        impl Serialize for Enabled<'_> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut map = serializer.serialize_map(Some(Provider::COUNT))?;
                for provider in Provider::ALL {
                    map.serialize_entry(provider.id(), &self.0.off[provider].is_none())?;
                }
                map.end()
            }
        }
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry("on", &self.0.on)?;
        map.serialize_entry("enabled", &Enabled(&self.0))?;
        map.end()
    }
}

#[derive(Serialize)]
struct ProviderInfo {
    id: Provider,
    label: &'static str,
    product: &'static str,
    title: &'static str,
    default_aliases: &'static [&'static str],
}

/// The setup of the run on `config`, which is the demo's with `demo`.
pub(crate) fn answer(config: &Config, demo: bool) -> Vec<u8> {
    answer_of(config, demo, ttam_core::platform::GRACEFUL_STOP, BUILD)
}

/// [`answer`] of a build made from `build`, on a system that can stop a
/// process gracefully with `graceful`.
fn answer_of(config: &Config, demo: bool, graceful: bool, build: Option<&str>) -> Vec<u8> {
    let home = if demo {
        Some(ttam_core::demo::HOME.to_owned())
    } else {
        ttam_core::settings::user_home()
            .ok()
            .map(|path| path.to_string_lossy().into_owned())
    };
    let millis = |duration: std::time::Duration| duration.as_millis() as u64;
    let setup = Setup {
        hello: Hello::of(build),
        demo,
        interval_ms: millis(config.settings.interval),
        stale_after_ms: crate::ui::stale_after(config.settings.interval),
        quiet_after_ms: crate::ui::QUIET_AFTER_MS,
        home,
        live_usage: LiveUsage(crate::ui::LiveUsage::of(config)),
        providers: Provider::ALL
            .into_iter()
            .map(|provider| {
                let spec = provider.spec();
                ProviderInfo {
                    id: provider,
                    label: spec.label,
                    product: spec.product,
                    title: spec.title,
                    default_aliases: spec.default_aliases,
                }
            })
            .collect(),
        graceful,
    };
    serde_json::to_vec(&setup).expect("the setup serializes")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::time::Duration;
    use ttam_core::wire::schema_check::{Schemas, WEB_API, unsafe_integers};

    fn config(interval: Duration, live_usage: bool, codex: bool) -> Config {
        let mut config = Config::unsaved(ttam_core::settings::Settings {
            homes: Default::default(),
            interval,
            diagnostics: vec![],
            live_usage: Some(live_usage),
            keychain: false,
            requests: true,
            programs: true,
            queries: Default::default(),
        });
        config.settings.queries[Provider::Codex].enabled = codex;
        config
    }

    fn setup(config: &Config, demo: bool) -> Value {
        let value = serde_json::from_slice(&answer(config, demo)).unwrap();
        Schemas::load().assert_valid(WEB_API, Some("Setup"), &value);
        let mut found = Vec::new();
        unsafe_integers(&value, "$", &mut found);
        assert!(found.is_empty(), "{found:?}");
        value
    }

    /// The page's tests read the demo's setup as `ttam --demo web` answers
    /// it on Linux, with the build of the recorded query conversations.
    #[test]
    fn json_samples_include_the_web_demo_setup() {
        let config = Config::unsaved(ttam_core::demo::config(Duration::from_secs(1)));
        let answer = answer_of(&config, true, true, Some("0123456789ab"));
        let text = String::from_utf8(answer).unwrap() + "\n";
        let value: Value = serde_json::from_str(&text).unwrap();
        Schemas::load().assert_valid(WEB_API, Some("Setup"), &value);
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/web/setup-demo.json");
        if std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
            assert!(
                std::env::var_os("TTAM_BLESS").is_some(),
                "{} changed; review and refresh with TTAM_BLESS=1 cargo test json_samples",
                path.display()
            );
            std::fs::write(&path, &text).unwrap();
        }
    }

    #[test]
    fn the_demo_setup_is_what_the_page_reads() {
        let value = setup(
            &Config::unsaved(ttam_core::demo::config(Duration::from_secs(1))),
            true,
        );
        assert!(
            value.get("run").is_none(),
            "the mark is a header of the answer"
        );
        assert_eq!(value["demo"], true);
        assert_eq!(value["home"], "/home/demo");
        assert_eq!(value["interval_ms"], 1000);
        assert_eq!(value["stale_after_ms"], 3000);
        assert_eq!(value["quiet_after_ms"], 900_000);
        let hello: Value = serde_json::from_str(&ttam_core::machine::lines::hello()).unwrap();
        assert_eq!(value["hello"], hello, "the hello of `ttam query`");
        assert_eq!(value["live_usage"]["on"], false);
        // One entry per provider, so a new provider reaches the page without
        // a change here. The parsed switches come sorted by name.
        let ids: Vec<&str> = Provider::ALL.iter().map(|p| p.id()).collect();
        let enabled = value["live_usage"]["enabled"].as_object().unwrap();
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        assert_eq!(
            enabled.keys().map(String::as_str).collect::<Vec<_>>(),
            sorted
        );
        assert!(enabled.values().all(|on| on == &json!(true)));
        let providers = value["providers"].as_array().unwrap();
        let listed: Vec<&str> = providers
            .iter()
            .map(|p| p["id"].as_str().unwrap())
            .collect();
        assert_eq!(listed, ids);
        assert_eq!(
            providers[0],
            json!({"id": "claude", "label": "Claude", "product": "Claude Code", "title": "CLAUDE CODE", "default_aliases": ["claude-code"]})
        );
    }

    /// The page shows every pane, whatever `[panes]` in the file says.
    #[test]
    fn the_setup_carries_no_pane_settings() {
        let mut config = config(Duration::from_secs(1), false, true);
        config.file.text = "[panes]\ncoverage = false\nplan = false\n".into();
        let value = setup(&config, false);
        assert!(value.get("hidden_panes").is_none(), "{value}");
    }

    #[test]
    fn the_setup_says_whether_the_system_can_stop_a_session_gracefully() {
        let value = setup(
            &Config::unsaved(ttam_core::demo::config(Duration::from_secs(1))),
            true,
        );
        assert_eq!(value["graceful"], cfg!(unix));
    }

    #[test]
    fn a_configured_setup_says_its_pace_home_and_queries() {
        let value = setup(&config(Duration::from_millis(250), true, false), false);
        assert_eq!(value["demo"], false);
        assert_eq!(value["interval_ms"], 250);
        assert_eq!(value["stale_after_ms"], 3000);
        let home = ttam_core::settings::user_home().ok();
        assert_eq!(
            value["home"].as_str(),
            home.as_ref().and_then(|home| home.to_str())
        );
        assert_eq!(value["live_usage"]["on"], true);
        assert_eq!(value["live_usage"]["enabled"]["codex"], false);
        assert_eq!(value["live_usage"]["enabled"]["claude"], true);
        let slow = setup(&config(Duration::from_secs(5), true, true), false);
        assert_eq!(slow["stale_after_ms"], 15_000);
        // Codex is asked by its program alone.
        let mut programs = config(Duration::from_secs(1), true, true);
        programs.settings.no_programs();
        let value = setup(&programs, false);
        assert_eq!(value["live_usage"]["enabled"]["codex"], false);
        assert_eq!(value["live_usage"]["enabled"]["claude"], true);
    }
}
