//! Extra providers, wide rows and more sessions than fit on screen.

use super::{
    DAY, HOUR, MB, MIN, S, demo_branch, demo_surface_source, finish, fnv, key, snapshot_at, window,
};
use crate::model::*;

/// The demo with three more Antigravity accounts, a Cursor and a Grok account
/// beside its own: one Antigravity account whose saved sign-in has expired
/// since its last reading, one whose sign-in expired before any reading, and
/// one whose sign-in names no account; the Cursor account read live, with its
/// plan's monthly share and its two parts, and a Cursor CLI session with its
/// worker server, beside a CLI before its first prompt; the Grok account read
/// live, with the one weekly window of a free account, and a Grok TUI session
/// in a turn. `--demo` itself shows none of them.
pub fn with_providers_at(now: u64) -> Snapshot {
    let mut s = snapshot_at(now);
    let ago = |ms: u64| now.saturating_sub(ms);
    let home = |label: &str, path: &str| HomeInfo {
        id: crate::wire::home_id_in_style(Provider::Antigravity, path, false),
        provider: Provider::Antigravity,
        label: label.into(),
        path: path.into(),
        present: Some(true),
    };
    let work = home("work", "/home/demo/profiles/work/antigravity-acp");
    let new = home("new", "/home/demo/profiles/new/antigravity-acp");
    let team = home("team", "/home/demo/profiles/team/antigravity-acp");
    let account = |home: &HomeInfo, windows: Vec<UsageWindow>, at_ms: u64| AccountUsage {
        provider: Provider::Antigravity,
        home_id: home.id.clone(),
        profile: home.label.clone(),
        same_account: None,
        plan: None,
        windows,
        observed_at_ms: Some(at_ms),
        source: "live Antigravity quota summary".into(),
        note: None,
        status: AccountStatus {
            live: true,
            ..AccountStatus::default()
        },
        reset_credits: None,
        output: None,
        sign_in: None,
    };
    let mut expired = account(
        &work,
        vec![
            window(
                Some("Gemini Models"),
                62.0,
                300,
                Some(now + 2 * HOUR),
                ago(40 * MIN),
            ),
            window(
                Some("Gemini Models"),
                48.0,
                10_080,
                Some(now + 3 * DAY),
                ago(40 * MIN),
            ),
        ],
        ago(40 * MIN),
    );
    expired.source = "cached Antigravity quota summary".into();
    expired.note = Some(crate::antigravity_usage::WORDS.expired.into());
    expired.status = AccountStatus {
        unusable: Some(crate::model::Unusable::Expired),
        ..AccountStatus::default()
    };
    let mut unread = account(&new, Vec::new(), 0);
    unread.observed_at_ms = None;
    unread.source = "Antigravity quota summary".into();
    unread.status = AccountStatus {
        unavailable: expired.note.clone(),
        unusable: Some(crate::model::Unusable::Expired),
        ..AccountStatus::default()
    };
    let mut unnamed = account(&team, Vec::new(), 0);
    unnamed.observed_at_ms = None;
    unnamed.source = "Antigravity quota summary".into();
    unnamed.status = AccountStatus {
        unavailable: Some(crate::antigravity_usage::WORDS.unnamed.into()),
        unusable: Some(crate::model::Unusable::Unnamed),
        ..AccountStatus::default()
    };
    s.account_usage.extend([expired, unread, unnamed]);
    s.homes.extend([work, new, team]);
    let cursor = HomeInfo {
        id: crate::wire::home_id_in_style(Provider::Cursor, "/home/demo/.cursor", false),
        provider: Provider::Cursor,
        label: "cursor".into(),
        path: "/home/demo/.cursor".into(),
        present: Some(true),
    };
    let read = ago(20 * S);
    let cycle = 30 * DAY / MIN;
    let month =
        |scope: Option<&str>, used: f64| window(scope, used, cycle, Some(now + 19 * DAY), read);
    s.account_usage.push(AccountUsage {
        provider: Provider::Cursor,
        home_id: cursor.id.clone(),
        profile: cursor.label.clone(),
        same_account: None,
        plan: None,
        windows: vec![
            month(None, 34.0),
            month(Some("Auto and Composer"), 52.0),
            month(Some("Other models"), 9.0),
        ],
        observed_at_ms: Some(read),
        source: "live Cursor period usage".into(),
        note: crate::cursor_usage::WORDS.shares.map(Into::into),
        status: AccountStatus {
            live: true,
            ..AccountStatus::default()
        },
        reset_credits: None,
        output: None,
        sign_in: None,
    });
    // The Cursor reader gives no effort, version, last activity or output:
    // nothing the CLI writes counts output, and only a prompt is dated.
    let conversation = Conversation::new(
        Provider::Cursor,
        cursor.id.clone(),
        "5c0ffee0-demo-4c1e-9a7b-000000009310",
    );
    let cli = key(9310);
    s.agents.push(Agent {
        id: "cursor-billing".into(),
        profile: cursor.label.clone(),
        name: "Tidy the billing exports".into(),
        activity_source: crate::providers::cursor::TURN_OPEN.into(),
        evidence: "open chat store and exact process start identity (synthetic)".into(),
        project: Some("~/Dev/billing".into()),
        branch: demo_branch("~/Dev/billing"),
        surface: Some("cli".into()),
        surface_source: Some(
            "Cursor CLI process with a chat: no subcommand, or agent, ls or resume".into(),
        ),
        model: Some("cursor-composer-2".into()),
        started_at_ms: Some(ago(25 * MIN)),
        usage: Usage {
            context_tokens: Some(41_200),
            context_capacity: Some(256_000),
            context_source: Some("Cursor chat store: the context tokens its root records".into()),
            context_capacity_source: Some(
                "Cursor chat store: the context window its root records".into(),
            ),
            ..Usage::default()
        },
        notes: vec!["Synthetic demo row.".into()],
        prompt: Prompt::Seen,
        ..Agent::session(conversation, cli)
    });
    s.resources.push(ResourceUsage {
        owner: cli,
        cpu_percent: Some(3.1),
        rss_bytes: 310 * MB,
        cpu_history: vec![0.6, 2.2, 3.8, 2.9, 3.1],
    });
    s.owners
        .insert(cli, crate::model::OwnerProcess::cli(Provider::Cursor));
    // Beside the CLI, holding no chat, and a CLI before its first prompt,
    // which the coverage note counts.
    for (pid, label, rss) in [
        (9311, "Cursor worker server", 118),
        (9330, "Cursor CLI", 140),
    ] {
        s.helpers.push(Helper {
            owner: key(pid),
            label: label.into(),
            detail: None,
            provider: Some(Provider::Cursor),
            cpu_percent: Some(0.0),
            cpu_history: vec![0.0],
            rss_bytes: rss * MB,
        });
    }
    s.diagnostics.push(Diagnostic::info(
        "cursor:cursor",
        "1 Cursor CLI process shows no chat. A CLI holds no chat store before a new chat's first prompt, and a chat it resumed is looked for among the older chat stores and may not be found yet.",
    ));
    s.homes.push(cursor);
    let grok = HomeInfo {
        id: crate::wire::home_id_in_style(Provider::Grok, "/home/demo/.grok", false),
        provider: Provider::Grok,
        label: "grok".into(),
        path: "/home/demo/.grok".into(),
        present: Some(true),
    };
    s.account_usage.push(AccountUsage {
        provider: Provider::Grok,
        home_id: grok.id.clone(),
        profile: grok.label.clone(),
        same_account: None,
        plan: None,
        windows: vec![window(None, 22.0, 10_080, Some(now + 5 * DAY), read)],
        observed_at_ms: Some(read),
        source: "live Grok billing".into(),
        note: None,
        status: AccountStatus {
            live: true,
            ..AccountStatus::default()
        },
        reset_credits: None,
        output: None,
        sign_in: None,
    });
    let tui = key(9410);
    let conversation = Conversation::new(
        Provider::Grok,
        grok.id.clone(),
        "01a20000-demo-7c1e-9a7b-000000009410",
    );
    s.agents.push(Agent {
        id: "grok-release-notes".into(),
        profile: grok.label.clone(),
        name: "Draft the release notes".into(),
        activity: Activity::Working,
        activity_source: "events.jsonl: a turn is under way".into(),
        activity_since_ms: Some(ago(2 * MIN)),
        evidence: "open session events file and exact process start identity (synthetic)".into(),
        project: Some("~/Dev/atlas".into()),
        branch: demo_branch("~/Dev/atlas"),
        surface: Some("cli".into()),
        surface_source: Some("grok process without a subcommand".into()),
        model: Some("grok-build".into()),
        effort: Some("high".into()),
        last_activity_ms: Some(ago(1_000)),
        started_at_ms: Some(ago(12 * MIN)),
        usage: Usage {
            context_tokens: Some(23_900),
            context_capacity: Some(256_000),
            context_source: Some("Grok signals.json: the context at the newest turn's end".into()),
            context_capacity_source: Some(
                "Grok signals.json: the context window at the newest turn's end".into(),
            ),
            ..Usage::default()
        },
        notes: vec!["Synthetic demo row.".into()],
        prompt: Prompt::Seen,
        ..Agent::session(conversation, tui)
    });
    s.resources.push(ResourceUsage {
        owner: tui,
        cpu_percent: Some(5.4),
        rss_bytes: 260 * MB,
        cpu_history: vec![1.1, 4.0, 6.3, 5.0, 5.4],
    });
    s.owners
        .insert(tui, crate::model::OwnerProcess::cli(Provider::Grok));
    s.homes.push(grok);
    finish(&mut s, now);
    s
}

/// A variant for wide frames: a long project path and long session names,
/// a second Codex host with two threads, and a fractional credit balance.
pub fn wide_at(now: u64) -> Snapshot {
    let mut s = snapshot_at(now);
    let mut agents = s.agents.iter_mut();
    let garden = agents.find(|agent| agent.id == "codex-personal-garden");
    let garden = garden.expect("demo row");
    garden.name = "Garden planner: compare the spring and autumn sowing schedules".into();
    garden.project = Some("~/Projects/garden/plans/2027/raised-beds/north-side".into());
    let template = s
        .agents
        .iter()
        .find(|agent| agent.id == "codex-work-release")
        .expect("demo row")
        .clone();
    for (id, name, project, minutes) in [
        (
            "codex-work-notes",
            "Draft release notes",
            "~/Dev/release/notes",
            20,
        ),
        (
            "codex-work-triage",
            "Triage open issues",
            "~/Dev/api/issues",
            35,
        ),
    ] {
        let mut agent = template.clone();
        agent.timeline.clear();
        agent.id = id.into();
        agent.name = name.into();
        agent.project = Some(project.into());
        agent.branch = demo_branch(project);
        agent.owner = key(7900);
        agent.surface = Some("app-server".into());
        agent.surface_source = Some(demo_surface_source(Provider::Codex, "app-server"));
        agent.activity = Activity::Idle;
        agent.activity_since_ms = Some(now.saturating_sub(minutes * MIN / 2));
        agent.conversation.session_id =
            format!("{:08x}-demo-4c1e-9a7b-{:012x}", fnv(id), fnv(name));
        agent.started_at_ms = Some(now.saturating_sub(minutes * MIN));
        agent.last_activity_ms = Some(now.saturating_sub(minutes * MIN / 2));
        s.owners.insert(
            agent.owner,
            crate::model::OwnerProcess::host("Codex app server"),
        );
        s.agents.push(agent);
    }
    s.resources.push(ResourceUsage {
        owner: key(7900),
        cpu_percent: Some(0.6),
        rss_bytes: 280 * MB,
        cpu_history: vec![0.2, 0.4, 0.6, 0.4, 0.6],
    });
    if let Some(credits) = s
        .account_usage
        .iter_mut()
        .find_map(|account| account.status.credits.as_mut())
    {
        credits.balance = Some("53137.25257".into());
    }
    finish(&mut s, now);
    s
}

/// A variant with `count` idle sessions in one group, for overflow tests.
pub fn overflow_at(now: u64, count: usize) -> Snapshot {
    let mut s = snapshot_at(now);
    let template = s.agents[4].clone();
    s.agents = (0..count)
        .map(|n| {
            let mut agent = template.clone();
            agent.id = format!("claude-overflow-{n:02}");
            agent.conversation.session_id = format!("{n:08x}-demo-4c1e-9a7b-000000000000");
            agent.name = format!("session-{n:02}");
            agent.owner = key(20_000 + n as u32);
            agent.shared_with = None;
            let age = (count - n) as u64 * MIN;
            agent.started_at_ms = Some(now.saturating_sub(age));
            agent.activity_since_ms = Some(now.saturating_sub(age / 2));
            agent.last_activity_ms = agent.activity_since_ms;
            agent
        })
        .collect();
    s.resources = s
        .agents
        .iter()
        .map(|agent| ResourceUsage {
            owner: agent.owner,
            cpu_percent: Some(0.2),
            rss_bytes: 120 * MB,
            cpu_history: vec![0.1, 0.2],
        })
        .collect();
    finish(&mut s, now);
    s
}
