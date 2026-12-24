mod history;
mod usage;

use crate::ui::{QUIET_AFTER_MS, export};
use history::{hosts, paused, worked, written};
use ttam_core::demo::{FROZEN_NOW_MS as NOW, HOME, snapshot_at, wide_at};
use ttam_core::model::{
    AccountUsage, Activity, Agent, Liveness, ProcessKey, Provider, ResourceUsage, Snapshot,
    TurnFailure, UsageWindow, WaitingFor,
};
use usage::{every_provider, resolved, usage_states};

fn agent<'a>(s: &'a mut Snapshot, id: &str) -> &'a mut Agent {
    s.agents
        .iter_mut()
        .find(|agent| agent.id == id)
        .unwrap_or_else(|| panic!("no demo row {id}"))
}

/// Puts a demo row in another state, without what its old one asked or met.
fn put(agent: &mut Agent, activity: Activity) {
    if agent.activity != activity {
        (agent.waiting_for, agent.failure) = (None, None);
    }
    agent.activity = activity;
}

/// The demo while no CPU rate is known, with every other value a cell can
/// lack taken away from some row, and names and models as a provider may
/// write them.
fn unknowns() -> Snapshot {
    let mut s = export::without_cpu_rates(snapshot_at(NOW));
    {
        let a = agent(&mut s, "claude-dev-72");
        a.surface = None;
        a.surface_source = None;
        a.model = None;
        a.project = Some(format!("{HOME}/Dev/scratch"));
        a.started_at_ms = None;
    }
    {
        let a = agent(&mut s, "claude-notes");
        a.last_activity_ms = None;
        a.last_tool = None;
        a.usage.context_tokens = None;
        a.usage.output_since_start = Some(725);
        a.effort = Some("minimal".into());
    }
    {
        let a = agent(&mut s, "claude-sdk-docs");
        a.model = Some("claude-sonnet-5-5-20261101[1m]".into());
        a.effort = Some("  ".into());
        a.surface = Some("A provider's own surface".into());
        a.usage.context_capacity = Some(0);
        a.usage.output_since_start = Some(1_500_000);
        a.last_tool = Some("mcp__browser__tabs__open_page".into());
    }
    {
        let a = agent(&mut s, "claude-ttam-ui-general");
        a.agent_type = Some(format!("{}\u{200f}", a.name));
    }
    agent(&mut s, "codex-personal-garden").profile = "Codex Default".into();
    {
        let a = agent(&mut s, "codex-work-release");
        a.name = "Release\tchecklist".into();
        a.last_tool = Some("commandExecution".into());
    }
    // TTAM began 23 minutes ago.
    for agent in &mut s.agents {
        let since = &mut agent.usage.output_counted_since_ms;
        *since = since.map(|_| NOW - 23 * 60_000);
    }
    s.resources.retain(|r| r.owner.pid != 9001);
    for r in &mut s.resources {
        match r.owner.pid {
            5520 => r.rss_bytes = 512 * 1024,
            3812 => r.rss_bytes = 3 << 30,
            _ => {}
        }
    }
    s
}

/// Two rows without a context window, an output delta, a model or a
/// project: the columns and the context cell that only such a table has.
fn bare() -> Snapshot {
    let mut s = snapshot_at(NOW);
    s.agents
        .retain(|a| ["codex-personal-garden", "codex-work-api"].contains(&a.id.as_str()));
    {
        let a = agent(&mut s, "codex-work-api");
        a.model = None;
        a.project = None;
        a.last_activity_ms = None;
        a.last_tool = None;
        a.usage.context_tokens = None;
        a.usage.output_since_start = None;
        a.started_at_ms = Some(NOW - 13 * 86_400_000);
    }
    let pids: Vec<u32> = s.agents.iter().map(|a| a.owner.pid).collect();
    s.resources.retain(|r| pids.contains(&r.owner.pid));
    for r in &mut s.resources {
        if r.owner.pid == 9001 {
            r.cpu_percent = Some(150.0);
            r.cpu_history = vec![40.0, 150.0];
            r.rss_bytes = 1536 << 20;
        } else {
            // An f32 that reads 23.5 at one decimal, where the f64 of its
            // JSON text reads 23.4.
            r.cpu_percent = Some(23.45);
        }
    }
    s.load_average = None;
    s
}

type Set = Box<dyn Fn(&mut Agent, &mut ResourceUsage)>;

/// Rows copied from the demo's `template`, each in a process of its own with
/// the CPU, the memory and the time in its state that `set` gives it.
fn rows_like(template: &str, rows: Vec<(String, Set)>) -> Snapshot {
    let mut s = snapshot_at(NOW);
    let base = agent(&mut s, template).clone();
    let resource = |pid: u32| ResourceUsage {
        owner: ProcessKey {
            pid,
            started: u64::from(pid) + 7_000,
        },
        cpu_percent: Some(0.0),
        rss_bytes: 100 << 20,
        cpu_history: Vec::new(),
    };
    s.agents.clear();
    s.resources.clear();
    for (n, (id, set)) in rows.into_iter().enumerate() {
        let mut a = base.clone();
        let mut r = resource(20_000 + n as u32);
        a.name.clone_from(&id);
        a.id = id;
        a.owner = r.owner;
        a.parent_id = None;
        a.shared_with = None;
        a.agent_type = None;
        a.started_at_ms = Some(NOW - 3_600_000);
        a.last_activity_ms = Some(NOW - 30_000);
        a.activity_since_ms = None;
        set(&mut a, &mut r);
        s.agents.push(a);
        s.resources.push(r);
    }
    s
}

/// Values at the edges of the terminal's rules: the quiet rule, the age,
/// context and CPU colours and every rounding of a cell, and text whose width
/// only a cluster-aware count gets right.
fn edges() -> Snapshot {
    let ago = |ms: u64| NOW - ms;
    let mut rows: Vec<(String, Set)> = vec![
        (
            // Carries a state of a later build, which can date it.
            "edge-thinking".into(),
            Box::new(move |a, _| {
                a.activity = Activity::Unknown;
                a.activity_since_ms = Some(ago(60_000));
                a.liveness = Liveness::Reported;
                a.last_activity_ms = Some(ago(QUIET_AFTER_MS));
            }),
        ),
        (
            "edge-unknown-quiet".into(),
            Box::new(move |a, _| {
                a.activity = Activity::Unknown;
                a.liveness = Liveness::Reported;
                a.last_activity_ms = Some(ago(QUIET_AFTER_MS));
            }),
        ),
        (
            "edge-working-quiet".into(),
            Box::new(move |a, _| {
                a.activity = Activity::Working;
                a.activity_since_ms = Some(ago(QUIET_AFTER_MS));
                a.liveness = Liveness::Reported;
                a.last_activity_ms = Some(ago(QUIET_AFTER_MS));
            }),
        ),
        (
            "edge-working-not-yet".into(),
            Box::new(move |a, _| {
                a.activity = Activity::Working;
                a.liveness = Liveness::Reported;
                a.last_activity_ms = Some(ago(QUIET_AFTER_MS - 1));
            }),
        ),
    ];
    // LAST and UP at each step of an age and of its colour, and LAST as wide
    // as its widest age.
    let ages: [(u64, u64); 10] = [
        (9_999, 59_999),
        (10_000, 60_000),
        (299_999, 3_599_999),
        (300_000, 3_600_000),
        (999, 35_999_999),
        (1_000, 36_000_000),
        (59_999, 86_399_999),
        (60_000, 86_400_000 + 3_599_999),
        (3_600_000, 864_000_000 - 1),
        (864_000_000 - 1, 864_000_000),
    ];
    for (n, (last, up)) in ages.into_iter().enumerate() {
        rows.push((
            format!("edge-age-{n}"),
            Box::new(move |a, _| {
                a.last_activity_ms = Some(ago(last));
                a.started_at_ms = Some(ago(up));
            }),
        ));
    }
    rows.push((
        "edge-age-long".into(),
        Box::new(move |a, _| {
            a.last_activity_ms = Some(ago(86_400_000 + 3_600_000));
            a.started_at_ms = Some(ago(1_000 * 86_400_000));
        }),
    ));
    // STATE's time at each step, beside words of each length, as wide as its
    // widest, and none beside a state that LAST ACTIVITY dates. The last two
    // were resumed long after their state began.
    let since: [(Activity, u64); 11] = [
        (Activity::Working, 59_999),
        (Activity::Waiting, 60_000),
        (Activity::Shell, 3_599_999),
        (Activity::Working, 3_600_000),
        (Activity::Waiting, 86_399_999),
        (Activity::Shell, 86_400_000),
        (Activity::Working, 100 * 86_400_000),
        (Activity::Idle, 60_000),
        (Activity::Suspended, 60_000),
        (Activity::Waiting, 43_200_000),
        (Activity::Idle, 43_200_000),
    ];
    for (n, (activity, ms)) in since.into_iter().enumerate() {
        rows.push((
            format!("edge-since-{n}"),
            Box::new(move |a, _| {
                a.activity = activity;
                a.activity_since_ms = Some(ago(ms));
                a.started_at_ms = Some(ago(if n < 9 { ms } else { 120_000 }));
            }),
        ));
    }
    // Each error that ends a turn, beside a tool that LAST no longer names,
    // and one of an unknown time.
    use TurnFailure::{Other, RateLimit, ServerError, SignIn, UsageLimit};
    let failed = [UsageLimit, RateLimit, ServerError, SignIn, Other];
    for (n, failure) in failed.into_iter().enumerate() {
        rows.push((
            format!("edge-failed-{n}"),
            Box::new(move |a, _| {
                a.activity = Activity::Failed;
                a.failure = Some(failure);
                a.activity_since_ms = Some(ago(QUIET_AFTER_MS));
                a.last_activity_ms = (failure != Other).then(|| ago(QUIET_AFTER_MS));
                a.last_tool = Some("Bash".into());
            }),
        ));
    }
    // What a session asks of you, also of a time that is not known.
    use WaitingFor::{Approval, Dialog, Question};
    for (n, asks) in [Approval, Question, Dialog].into_iter().enumerate() {
        rows.push((
            format!("edge-asks-{n}"),
            Box::new(move |a, _| {
                a.activity = Activity::Waiting;
                a.waiting_for = Some(asks);
                a.activity_since_ms = (asks != Dialog).then(|| ago(QUIET_AFTER_MS));
                a.last_tool = Some("Bash".into());
            }),
        ));
    }
    // LAST of working sessions, silent for long and just not, and of those
    // whose subagent is silent too, is of unknown age, or has one that is not,
    // and of which a model call or output was counted since.
    let silent: [(&str, Option<&str>, Activity, Option<u64>); 13] = [
        ("alone", None, Activity::Working, Some(QUIET_AFTER_MS)),
        ("not-yet", None, Activity::Working, Some(QUIET_AFTER_MS - 1)),
        ("idle", None, Activity::Idle, Some(QUIET_AFTER_MS)),
        ("both", None, Activity::Working, Some(QUIET_AFTER_MS)),
        (
            "both-1",
            Some("both"),
            Activity::Working,
            Some(QUIET_AFTER_MS),
        ),
        ("undated", None, Activity::Working, Some(QUIET_AFTER_MS)),
        ("undated-1", Some("undated"), Activity::Working, None),
        ("deep", None, Activity::Working, Some(QUIET_AFTER_MS)),
        ("deep-1", Some("deep"), Activity::Idle, Some(QUIET_AFTER_MS)),
        ("deep-2", Some("deep-1"), Activity::Working, Some(1_000)),
        ("called", None, Activity::Working, Some(QUIET_AFTER_MS)),
        ("wrote", None, Activity::Working, Some(QUIET_AFTER_MS)),
        (
            "wrote-1",
            Some("wrote"),
            Activity::Working,
            Some(QUIET_AFTER_MS),
        ),
    ];
    for (id, parent, activity, last) in silent {
        rows.push((
            format!("edge-silent-{id}"),
            Box::new(move |a, _| {
                a.parent_id = parent.map(|parent| format!("edge-silent-{parent}"));
                a.activity = activity;
                a.last_activity_ms = last.map(ago);
                // A model call or output counted a second ago. A reported
                // agent is quiet all the same.
                a.usage.context_observed_at_ms = (id == "called").then(|| ago(1_000));
                a.usage.observed_at_ms = (id == "wrote-1").then(|| ago(1_000));
                if id == "wrote-1" {
                    a.liveness = Liveness::Reported;
                }
            }),
        ));
    }
    // CONTEXT at each rounding of its share, its colour and its meter, with
    // token counts and output deltas at each unit's edge.
    let contexts: [(u64, u64, u64); 14] = [
        (5, 1_000, 999),
        (15, 1_000, 1_000),
        (25, 1_000, 9_949),
        (100, 1_000, 9_950),
        (300, 1_000, 999_499),
        (599, 1_000, 999_500),
        (600, 1_000, 999_999),
        (899, 1_000, 1_000_000),
        (900, 1_000, 1_049_999),
        (1_000, 1_000, 1_050_000),
        (1_200, 1_000, 99_949_999),
        (9_950, 1_000_000, 99_950_000),
        (999_500, 2_000_000, 0),
        (9_995_000, 20_000_000, 1),
    ];
    for (n, (used, capacity, out)) in contexts.into_iter().enumerate() {
        rows.push((
            format!("edge-ctx-{n}"),
            Box::new(move |a, _| {
                a.usage.context_tokens = Some(used);
                a.usage.context_capacity = Some(capacity);
                a.usage.output_since_start = Some(out);
            }),
        ));
    }
    // CPU and MEM at each rounding of a percentage, of a sparkline level and
    // of a unit, and the colour's edge at 1%.
    let cpus: [(f32, &[f32], u64); 10] = [
        (0.99, &[0.99, 1.0], 0),
        (1.0, &[1.785_714_3, 5.357_143], 1),
        (0.95, &[8.928_572, 12.5], 1_023),
        (0.05, &[16.071_428, 19.642_857], 1_024),
        (9.95, &[23.214_285, 25.0], (1 << 20) - 1),
        (99.94, &[30.0, 0.0], 1 << 20),
        (99.95, &[99.95, 99.94], 1_048_051_712),
        (99.96, &[0.0, 200.0], (1_000 << 20) - 1),
        (100.0, &[100.0], 1_000 << 20),
        (100.5, &[0.5; 9], 1_127_428_915),
    ];
    for (n, (cpu, history, rss)) in cpus.into_iter().enumerate() {
        rows.push((
            format!("edge-cpu-{n}"),
            Box::new(move |_, r| {
                r.cpu_percent = Some(cpu);
                r.cpu_history = history.to_vec();
                r.rss_bytes = rss;
            }),
        ));
    }
    // Surfaces cut to the terminal's 12 cells, and names, models, tools and
    // projects whose clusters are wide, zero-width, combined or emoji.
    let texts: [(&str, &str); 6] = [
        ("ｶﾞｷﾞｸﾞｹﾞｺﾞｻﾞｼﾞ", "👩\u{200d}👩\u{200d}👧\u{200d}👦 family plan"),
        (
            "日本語のサーフェス",
            "❤\u{fe0f} e\u{301}te\u{301} ⌚\u{fe0e}",
        ),
        ("👍🏽👍🏽👍🏽👍🏽👍🏽👍🏽👍🏽", "🇳🇱🇧🇪 1\u{fe0f}\u{20e3} नमस्ते"),
        ("ｈｅｌｌｏ ｗｏｒｌｄ", "a\u{200b}b\u{ad}c\u{feff}d"),
        (
            "e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}",
            "한국어 \u{1100}\u{1161}\u{11a8}",
        ),
        (
            "ｶ\u{3099}ｷ\u{3099}ｸ\u{3099}ｹ\u{3099}ｺ\u{3099}ｻ\u{3099}ｼ\u{3099}",
            "🧑🏽\u{200d}💻 ☝🏽 🏴\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}",
        ),
    ];
    for (n, (surface, text)) in texts.into_iter().enumerate() {
        rows.push((
            format!("edge-text-{n}"),
            Box::new(move |a, _| {
                a.surface = Some(surface.into());
                a.name = text.into();
                a.model = Some(format!("{text}-5-5"));
                a.last_tool = Some(format!("mcp__{text}__tool"));
                a.project = Some(format!("{HOME}/Dev/{text}/src/{surface}"));
            }),
        ));
    }
    for used in [545_000, 575_000, 999_999, 1_000_001] {
        rows.push((
            format!("edge-window-{used}"),
            Box::new(move |a, _| {
                a.usage.context_tokens = Some(used);
            }),
        ));
    }
    // A window whose source is not recorded, and more notes than a session
    // usually has.
    rows.push((
        "edge-notes".into(),
        Box::new(|a, _| {
            a.usage.context_tokens = Some(50_000);
            a.usage.context_capacity = Some(200_000);
            a.usage.context_capacity_source = None;
            a.notes = (1..=12).map(|n| format!("synthetic note {n}")).collect();
        }),
    ));
    rows_like("claude-dev-72", rows)
}

/// Two homes with sessions on the same two host processes: each group draws
/// its own line for the second host.
fn two_homes() -> Snapshot {
    let mut s = snapshot_at(NOW);
    let base = agent(&mut s, "codex-work-release").clone();
    let host = |pid: u32| ProcessKey {
        pid,
        started: u64::from(pid) + 7_000,
    };
    s.agents.clear();
    s.resources.clear();
    for (id, profile, pid) in [
        ("work-one", "codex-work", 7_100),
        ("work-two", "codex-work", 7_200),
        ("personal-one", "codex-personal", 7_100),
        ("personal-two", "codex-personal", 7_200),
    ] {
        let home = s.homes.iter().find(|home| home.label == profile).unwrap();
        let mut a = base.clone();
        a.id = id.into();
        a.name = id.into();
        a.home_id = home.id.clone();
        a.conversation.home_id = home.id.clone();
        a.profile = profile.into();
        a.owner = host(pid);
        s.agents.push(a);
    }
    for (pid, cpu) in [(7_100, 3.5), (7_200, 0.4)] {
        s.resources.push(ResourceUsage {
            owner: host(pid),
            cpu_percent: Some(cpu),
            rss_bytes: 200 << 20,
            cpu_history: vec![cpu],
        });
    }
    s
}

/// [`two_homes`] with both homes under one label: each group still draws its
/// own line for the second host.
fn two_homes_one_label() -> Snapshot {
    let mut s = two_homes();
    for home in s
        .homes
        .iter_mut()
        .filter(|home| home.label == "codex-personal")
    {
        home.label = "codex-work".into();
    }
    for a in s
        .agents
        .iter_mut()
        .filter(|a| a.profile == "codex-personal")
    {
        a.profile = "codex-work".into();
    }
    s
}

/// Codex's second home under the first one's label, and a row of a home that
/// is not listed: groups follow `homes` and part by home, whatever the label.
fn one_label() -> Snapshot {
    let mut s = snapshot_at(NOW);
    let personal = agent(&mut s, "codex-personal-garden").home_id.clone();
    for home in s.homes.iter_mut().filter(|home| home.id == personal) {
        home.label = "codex-work".into();
    }
    for a in s.agents.iter_mut().filter(|a| a.home_id == personal) {
        a.profile = "codex-work".into();
    }
    let mut unlisted = agent(&mut s, "codex-work-release").clone();
    unlisted.id = "unlisted-release".into();
    unlisted.home_id = "codex-0000000000000009".into();
    unlisted.conversation.home_id = unlisted.home_id.clone();
    unlisted.profile = "a-codex-home".into();
    s.agents.push(unlisted);
    s
}

/// A row that reads another's context, in a table where no row has a known
/// context window: the context cell is ten cells wide.
fn shared_without_window() -> Snapshot {
    let mut s = snapshot_at(NOW);
    s.agents
        .retain(|a| ["claude-dev-72", "claude-dev-72-reader"].contains(&a.id.as_str()));
    for a in &mut s.agents {
        a.usage.context_capacity = None;
    }
    let pids: Vec<u32> = s.agents.iter().map(|a| a.owner.pid).collect();
    s.resources.retain(|r| pids.contains(&r.owner.pid));
    s
}

/// One row with nothing but its state, its name and its process.
fn lone() -> Snapshot {
    let mut s = snapshot_at(NOW);
    s.agents.retain(|a| a.id == "claude-dev-72");
    let a = agent(&mut s, "claude-dev-72");
    a.surface = None;
    a.surface_source = None;
    a.project = None;
    a.model = None;
    a.effort = None;
    a.last_activity_ms = None;
    a.last_tool = None;
    a.started_at_ms = None;
    a.usage.context_tokens = None;
    a.usage.output_since_start = None;
    s.resources.clear();
    s
}

/// One terminal row with a last activity and no tool: SURFACE and LAST
/// ACTIVITY are too narrow for their long headers.
fn cli_row() -> Snapshot {
    let mut s = snapshot_at(NOW);
    s.agents.retain(|a| a.id == "claude-dev-72");
    agent(&mut s, "claude-dev-72").last_tool = None;
    s.resources.retain(|r| r.owner.pid == 3812);
    s
}

fn empty(generation: u64) -> Snapshot {
    let mut s = snapshot_at(NOW);
    s.generation = generation;
    s.agents.clear();
    s.resources.clear();
    s
}

/// Processes of a provider and no session, as when its app is open.
fn helpers_alone() -> Snapshot {
    let mut s = empty(4);
    s.account_usage.clear();
    s.diagnostics.clear();
    s.events.clear();
    s
}

/// A snapshot with no rows, for the PLAN card of `accounts`.
fn accounts_only(accounts: Vec<AccountUsage>) -> Snapshot {
    let mut s = helpers_alone();
    s.helpers.clear();
    s.account_usage = accounts;
    s
}

/// The demo's accounts beside each other provider's: Antigravity's model
/// families, with a sign-in expired after a reading, one expired before any
/// and one that names no account, Cursor's month and Grok's week.
fn providers() -> Snapshot {
    accounts_only(ttam_core::demo::with_providers_at(NOW).account_usage)
}

/// An account of `provider` on the home `profile`, read `read` ms ago.
fn account(
    provider: Provider,
    profile: &str,
    read: Option<u64>,
    windows: Vec<UsageWindow>,
) -> AccountUsage {
    AccountUsage {
        provider,
        home_id: ttam_core::wire::home_id_in_style(provider, &format!("{HOME}/{profile}"), false),
        profile: profile.into(),
        same_account: None,
        plan: None,
        windows,
        observed_at_ms: read.map(|ms| NOW - ms),
        source: "invented".into(),
        note: None,
        status: ttam_core::model::AccountStatus::default(),
        reset_credits: None,
        output: None,
        sign_in: None,
    }
}

/// The snapshots the cases draw, but the demo, which is the JSON sample.
/// Those for the agents table leave out the parts no cell reads.
pub(super) fn snapshots() -> Vec<(&'static str, Snapshot)> {
    let mut output = lone();
    output.agents[0].usage = ttam_core::model::Usage {
        output_since_start: Some(725),
        stored_total_tokens: Some(9_000_000),
        ..Default::default()
    };
    let mut no_capacity = shared_without_window();
    agent(&mut no_capacity, "claude-dev-72")
        .usage
        .output_since_start = Some(12_000_000);
    let mut named = vec![
        ("wide", wide_at(NOW)),
        ("unknowns", unknowns()),
        ("bare", bare()),
        ("empty", empty(4)),
        ("collecting", empty(0)),
        ("edges", edges()),
        ("two homes", two_homes()),
        ("two homes one label", two_homes_one_label()),
        ("one label", one_label()),
        ("shared without a window", shared_without_window()),
        ("lone", lone()),
        ("output only", output),
        ("output without capacity", no_capacity),
        ("cli row", cli_row()),
        // A Cursor CLI session among the other providers' rows.
        ("more providers", ttam_core::demo::with_providers_at(NOW)),
        ("pauses", paused()),
        ("projects", worked()),
    ];
    for (_, s) in &mut named {
        s.helpers.clear();
        s.diagnostics.clear();
        s.events.clear();
        s.account_usage.clear();
    }
    named.extend([
        ("providers", providers()),
        ("usage states", usage_states()),
        ("resolved", resolved()),
        ("every provider", every_provider()),
        ("hosts", hosts()),
        ("written", written()),
        ("helpers alone", helpers_alone()),
    ]);
    named
}
