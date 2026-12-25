use super::*;
use std::time::Duration;
use ttam_core::model::Provider;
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
    Ok(FileSettings::parse(text)?.layout)
}

#[test]
fn panes_and_layout_default_to_the_plan() {
    let layout = layout_of("").unwrap();
    assert_eq!(layout, LayoutSettings::default());
    assert_eq!(
        layout.order.map(Pane::name),
        [
            "plan",
            "agents",
            "details",
            "events",
            "resources",
            "helpers",
            "coverage"
        ]
    );
    assert_eq!(
        layout.priority.map(Pane::name),
        [
            "agents",
            "plan",
            "resources",
            "events",
            "details",
            "helpers",
            "coverage"
        ]
    );
    let shown: Vec<_> = Pane::ALL
        .into_iter()
        .filter(|&pane| layout.panes.shown(pane))
        .map(Pane::name)
        .collect();
    assert_eq!(shown, ["plan", "agents", "events", "resources"]);
    assert_eq!(
        (layout.two_columns_width, layout.three_columns_width),
        (110, 240)
    );
    assert!(layout.stack_helpers_coverage);
    assert_eq!(layout.spacing, 1);
}

#[test]
fn panes_and_layout_keys_are_read() {
    let layout = layout_of(
        "[panes]\nagents = true\nplan = false\nevents = false\nhelpers = true\ncoverage = true\n\
         [layout]\norder = ['agents', 'events', 'helpers', 'coverage', 'details', 'plan', 'resources']\n\
         priority = ['plan', 'agents', 'coverage', 'helpers', 'events', 'details', 'resources']\n\
         two_columns_width = 120\nthree_columns_width = 120\nstack_helpers_coverage = false\n\
         spacing = 2\n",
    )
    .unwrap();
    assert_eq!(
        layout.panes,
        Panes {
            plan: false,
            events: false,
            resources: true,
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
    'resources',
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
    let order = [
        "plan",
        "agents",
        "events",
        "details",
        "coverage",
        "helpers",
        "resources",
    ];
    let text = set(
        COMMENTED,
        "layout.priority",
        List(order.map(String::from).to_vec()),
    );
    assert!(
        text.contains(
            "priority = [\n    \"plan\",\n    \"agents\",\n    \"events\",\n    \"details\",\n    \"coverage\",\n    \"helpers\",\n    \"resources\",\n]"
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
            "# kept longest first\npriority = [\n    'agents',\n    'plan',\n    'resources',\n    'events',\n    'details',\n    'helpers',\n    'coverage',\n]\n",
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
    let order = [
        "plan",
        "agents",
        "events",
        "details",
        "coverage",
        "helpers",
        "resources",
    ];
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
    let names = |panes: [&str; 7]| List(panes.map(String::from).to_vec());
    let order = [
        "agents",
        "events",
        "resources",
        "helpers",
        "coverage",
        "details",
        "plan",
    ];
    let priority = [
        "plan",
        "agents",
        "resources",
        "coverage",
        "helpers",
        "events",
        "details",
    ];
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
            resources: true,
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
