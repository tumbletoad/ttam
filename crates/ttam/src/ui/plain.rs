//! Plain output: `--once` and redirected streams.

use super::{
    EVENTS_MAX, PRODUCT_NAME, blocks,
    cards::{coverage_label, event_segs, sorted_events},
    plan::source_name,
    table::{agent_name_text, model_text},
    text::{
        ContextForm, age, bytes, clean, context_counts, context_share, cpu_text, group_title,
        no_sessions, out_tokens, plural, project_of, short_path, tokens, tool_label, total_cpu,
    },
    theme::{Palette, Theme},
    tree::{AgentRow, tree_prefix},
    view::{Owned, Row, Shown, View},
};
use ttam_core::model::{Agent, Liveness, Snapshot, TurnFailure, WaitingFor};

/// The most helpers and coverage notes `--once` lists.
const ONCE_MAX: usize = 32;

/// The line that counts the `what` beyond [`ONCE_MAX`], when there are any.
fn once_more(out: &mut String, total: usize, what: &str) {
    use std::fmt::Write as _;
    if total > ONCE_MAX {
        let _ = writeln!(out, "  … {} more {what}", total - ONCE_MAX);
    }
}

/// A stable, escape-free snapshot for `--once` and redirection. Ages are
/// relative to the snapshot's capture time, and usage to when its windows
/// were chosen.
pub fn format_once(snapshot: &Snapshot) -> String {
    use std::fmt::Write as _;
    let at_ms = snapshot.captured_at_ms;
    let view = View::build(snapshot, "", at_ms);
    let home = ttam_core::settings::user_home()
        .ok()
        .map(|path| path.to_string_lossy().into_owned());
    let c = view.counts();
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{PRODUCT_NAME}{}",
        if snapshot.host.trim().is_empty() {
            String::new()
        } else {
            format!(" · {}", clean(&snapshot.host))
        }
    );
    let mut counts = vec![
        plural(c.agents, "agent", "agents"),
        format!("{} working", c.working),
    ];
    for (n, label) in [
        (c.waiting, "waiting"),
        (c.shell, "shell"),
        (c.failed, "failed"),
        (c.idle, "idle"),
        (c.suspended, "suspended"),
        (c.quiet, "quiet"),
        (c.unknown, "unknown"),
    ] {
        if n > 0 {
            counts.push(format!("{n} {label}"));
        }
    }
    if c.subagents > 0 {
        counts.push(format!(
            "{} ({} reported)",
            plural(c.subagents, "subagent", "subagents"),
            c.reported
        ));
    }
    let _ = writeln!(out, "{}", counts.join(" · "));
    if snapshot.resources.is_empty() {
        // Without a session there is nothing to measure.
        if !snapshot.agents.is_empty() {
            let _ = writeln!(out, "resources: not measured");
        }
    } else {
        let cpu = total_cpu(snapshot.resources.iter().map(|r| r.cpu_percent));
        let mem = snapshot
            .resources
            .iter()
            .map(|r| r.rss_bytes)
            .fold(0, u64::saturating_add);
        let mut line = format!(
            "cpu {} · mem {} · {} hosting process{}, each counted once",
            cpu_text(cpu),
            bytes(mem),
            snapshot.resources.len(),
            if snapshot.resources.len() == 1 {
                ""
            } else {
                "es"
            }
        );
        if let Some(load) = snapshot.load_average {
            line.push_str(&format!(
                " · load {:.2} {:.2} {:.2}",
                load[0], load[1], load[2]
            ));
        }
        let _ = writeln!(out, "{line}");
    }
    let _ = writeln!(
        out,
        "scan {} ms · generation {}",
        snapshot.collection_ms, snapshot.generation
    );
    if snapshot.generation == 0 {
        let _ = writeln!(out, "\nWaiting for the first collection.");
    } else if snapshot.agents.is_empty() {
        let _ = writeln!(out, "\n{}", no_sessions());
    }
    for row in &view.rows {
        match row {
            Row::Group(g) => {
                let mut title = format!(
                    "\n{} · {}",
                    group_title(g.provider, &g.profile),
                    plural(g.sessions, "session", "sessions")
                );
                if g.subagents > 0 {
                    title.push_str(&format!(
                        " · {}",
                        plural(g.subagents, "subagent", "subagents")
                    ));
                }
                for host in &g.hosts {
                    let numbers = view
                        .host(*host)
                        .usage
                        .map(|r| {
                            format!(
                                " · cpu {} · mem {}",
                                cpu_text(r.cpu_percent),
                                bytes(r.rss_bytes)
                            )
                        })
                        .unwrap_or_default();
                    title.push_str(&format!(
                        " · host {}{numbers} · {}",
                        host.pid,
                        plural(view.host(*host).threads, "thread", "threads")
                    ));
                }
                let _ = writeln!(out, "{title}");
            }
            Row::Agent(a) => {
                let _ = writeln!(
                    out,
                    "  {}{}",
                    tree_prefix(a),
                    once_agent(&view, a, at_ms, home.as_deref())
                );
            }
            // The group's title lists every host.
            Row::Host(..) | Row::Gap => {}
        }
    }
    let usage_at = snapshot.usage_at_ms.unwrap_or(at_ms);
    if snapshot.account_usage.is_empty() {
        let _ = writeln!(
            out,
            "\nUsage:\n  no readings · `--live-usage` asks the providers"
        );
    } else {
        let _ = writeln!(
            out,
            "\nUsage, with the time to each reset (`ttam usage` says more):"
        );
        let usage = blocks::once_usage(&snapshot.account_usage, &snapshot.homes, usage_at);
        for line in usage.lines() {
            let _ = writeln!(out, "  {line}");
        }
    }
    let events = sorted_events(snapshot);
    if !events.is_empty() {
        let _ = writeln!(out, "\nEvents (newest first):");
        let events = &events[..events.len().min(EVENTS_MAX)];
        let lines = event_segs(events, at_ms, Theme::new(Palette::Mono), 0, usize::MAX);
        for (event, segs) in events.iter().zip(lines) {
            // Drop the right-aligned age cell; print it as a readable age.
            let text: String = segs.into_iter().skip(1).map(|s| s.text).collect();
            let _ = writeln!(
                out,
                "  {:>4} ago {}",
                age(at_ms.saturating_sub(event.at_ms)),
                text.trim()
            );
        }
    }
    if !snapshot.helpers.is_empty() {
        let _ = writeln!(out, "\nHelpers (not counted as agents):");
        for helper in snapshot.helpers.iter().take(ONCE_MAX) {
            let detail = helper
                .detail
                .as_deref()
                .map(|d| format!(" · {}", clean(d)))
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "  {}{detail} · pid {} · cpu {} · mem {}",
                clean(&helper.label),
                helper.owner.pid,
                cpu_text(helper.cpu_percent),
                bytes(helper.rss_bytes)
            );
        }
        once_more(&mut out, snapshot.helpers.len(), "helpers");
    }
    if !snapshot.diagnostics.is_empty() {
        let _ = writeln!(out, "\nCoverage:");
        for diagnostic in snapshot.diagnostics.iter().take(ONCE_MAX) {
            let label = coverage_label(diagnostic.severity);
            let _ = writeln!(
                out,
                "  {label} · {}: {}",
                source_name(&diagnostic.source),
                clean(&diagnostic.message)
            );
        }
        once_more(&mut out, snapshot.diagnostics.len(), "coverage notes");
    }
    let _ = writeln!(
        out,
        "\nVerified rows have an exact live owner. Reported subagents come from provider metadata under a verified parent. Context is the latest call only; unknown stays unknown."
    );
    out
}

/// How long the row has been in its state, where that is known. It had lasted
/// until the pass, also when the clock went back since. A session that was
/// resumed can have gone idle before it started here.
pub(super) fn lasted(s: &Snapshot, agent: &Agent, at_ms: u64) -> Option<u64> {
    let since = agent.activity_since_ms?;
    let since = since.max(agent.started_at_ms.unwrap_or(0));
    Some(at_ms.max(s.captured_at_ms).saturating_sub(since))
}

/// A state, how long it has been so, and the error that brought it about or
/// what it asks of you.
pub(super) fn state_text(shown: Shown, lasted: Option<u64>, agent: &Agent) -> String {
    let mut text = shown.label().to_owned();
    if let Some(ms) = lasted.filter(|_| shown != Shown::Quiet) {
        text += &format!(" for {}", age(ms));
    }
    let failure = agent.failure.map(TurnFailure::label);
    if let Some(why) = failure.or(agent.waiting_for.map(WaitingFor::label)) {
        text += &format!(": {why}");
    }
    text
}

fn once_agent(view: &View<'_>, row: &AgentRow, at_ms: u64, home: Option<&str>) -> String {
    let agent = &view.s.agents[row.index];
    let mut parts = vec![
        agent_name_text(agent, row.depth),
        state_text(view.shown[row.index], lasted(view.s, agent, at_ms), agent),
        match agent.liveness {
            Liveness::Confirmed => "verified".into(),
            Liveness::Reported => "reported".into(),
        },
    ];
    if let Some(surface) = &view.surface[row.index] {
        parts.push(format!("surface {surface}"));
    }
    match view.owned(row.index) {
        Owned::Own(resource) => {
            parts.push(format!("pid {}", agent.owner.pid));
            if let Some(r) = resource {
                parts.push(format!(
                    "cpu {} · mem {}",
                    cpu_text(r.cpu_percent),
                    bytes(r.rss_bytes)
                ));
            }
        }
        Owned::Hosted(host) => parts.push(format!("hosted by pid {}", host.pid)),
        Owned::InParent => parts.push(format!("in parent pid {}", agent.owner.pid)),
    }
    if let Some(model) = &agent.model {
        parts.push(model_text(agent, model));
    }
    if let Some(writer) = agent.shared_with {
        parts.push(format!("context on shared writer pid {}", writer.pid));
    } else {
        parts.push(
            match (
                agent.usage.context_tokens,
                agent.usage.context_capacity.filter(|&c| c > 0),
            ) {
                (Some(used), Some(capacity)) => {
                    let (value, limit) = context_counts(used, capacity);
                    let share = context_share(used, capacity, ContextForm::Full);
                    format!("context {value}/{limit} {share}")
                }
                (Some(used), None) => format!("context {} of unknown window", tokens(used)),
                (None, _) => "context —".into(),
            },
        );
    }
    if let Some(out) = agent.usage.output_since_start.filter(|&n| n > 0) {
        parts.push(format!("{} out", out_tokens(out)));
    }
    match (agent.last_activity_ms, &agent.last_tool) {
        (Some(at), Some(tool)) => parts.push(format!(
            "last {} ago {}",
            age(at_ms.saturating_sub(at)),
            tool_label(tool)
        )),
        (Some(at), None) => parts.push(format!("last {} ago", age(at_ms.saturating_sub(at)))),
        (None, Some(tool)) => parts.push(format!("last tool {}", tool_label(tool))),
        (None, None) => {}
    }
    if let Some(start) = agent.started_at_ms {
        parts.push(format!("up {}", age(at_ms.saturating_sub(start))));
    }
    if row.depth == 0
        && let Some(project) = project_of(agent)
    {
        parts.push(short_path(project, home, 60));
        if let Some(branch) = &agent.branch {
            parts.push(format!("branch {}", clean(branch)));
        }
    }
    parts.join(" · ")
}
