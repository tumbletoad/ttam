//! Plain output: `--once` and redirected streams.

use super::{
    EVENTS_MAX, PRODUCT_NAME, blocks,
    cards::{coverage_label, event_segs, sorted_diagnostics, sorted_events},
    plan::source_name,
    table::{agent_name_text, model_text},
    text::{
        ContextForm, age, bytes, clean, context_counts, context_share, cpu_text, group_title,
        no_sessions, out_tokens, plural, project_of, short_path, tokens, tool_label, total_cpu,
    },
    theme::{Palette, Theme},
    tree::{AgentRow, tree_prefix},
    view::{Counts, GroupRow, Owned, Row, Shown, View},
};
use ttam_core::model::{Agent, Liveness, Snapshot, TurnFailure, WaitingFor};

/// The most helpers and coverage notes `--once` lists.
const ONCE_MAX: usize = 32;

/// A stable, escape-free snapshot for `--once` and redirection. Ages are
/// relative to the snapshot's capture time, and usage to when its windows
/// were chosen.
pub fn format_once(snapshot: &Snapshot) -> String {
    let at_ms = snapshot.captured_at_ms;
    let view = View::build(snapshot, "", at_ms);
    let named = !snapshot.host.trim().is_empty();
    let host = named.then(|| format!(" · {}", clean(&snapshot.host)));
    let host = host.unwrap_or_default();
    let mut lines = vec![format!("{PRODUCT_NAME}{host}"), counts_line(&view.counts())];
    lines.extend(resources_line(snapshot));
    lines.push(format!(
        "scan {} ms · generation {}",
        snapshot.collection_ms, snapshot.generation
    ));
    lines.extend(agent_lines(&view, at_ms));
    lines.extend(usage_lines(snapshot, at_ms));
    lines.extend(event_lines(snapshot, at_ms));
    lines.extend(listed(
        "Helpers (not counted as agents):",
        "helpers",
        &snapshot.helpers,
        |helper| {
            let detail = helper.detail.as_deref().map(clean);
            let detail = detail.map(|d| format!(" · {d}")).unwrap_or_default();
            let used = cpu_mem(helper.cpu_percent, helper.rss_bytes);
            let label = clean(&helper.label);
            format!("{label}{detail} · pid {} · {used}", helper.owner.pid)
        },
    ));
    lines.extend(listed(
        "Coverage:",
        "coverage notes",
        &sorted_diagnostics(snapshot),
        |note| {
            let (label, source) = (coverage_label(note.severity), source_name(&note.source));
            format!("{label} · {source}: {}", clean(&note.message))
        },
    ));
    lines.push(String::new());
    lines.push("Verified rows have an exact live owner. Reported subagents come from provider metadata under a verified parent. Context is the latest call only; unknown stays unknown.".into());
    // The last line ends as the others do.
    lines.push(String::new());
    lines.join("\n")
}

/// The lines under `title` of the first [`ONCE_MAX`] of `items`, and how many
/// more `what` there are. Nothing when there are none.
fn listed<T>(title: &str, what: &str, items: &[T], line: impl Fn(&T) -> String) -> Vec<String> {
    if items.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![String::new(), title.to_owned()];
    let shown = items.iter().take(ONCE_MAX);
    lines.extend(shown.map(|item| format!("  {}", line(item))));
    if items.len() > ONCE_MAX {
        lines.push(format!("  … {} more {what}", items.len() - ONCE_MAX));
    }
    lines
}

fn cpu_mem(cpu: Option<f32>, rss: u64) -> String {
    format!("cpu {} · mem {}", cpu_text(cpu), bytes(rss))
}

/// How many agents there are, by state, and how many subagents.
fn counts_line(c: &Counts) -> String {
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
        let subagents = plural(c.subagents, "subagent", "subagents");
        counts.push(format!("{subagents} ({} reported)", c.reported));
    }
    counts.join(" · ")
}

/// What the hosting processes use together. Without a session there is
/// nothing to measure.
fn resources_line(snapshot: &Snapshot) -> Option<String> {
    let resources = &snapshot.resources;
    if resources.is_empty() {
        return (!snapshot.agents.is_empty()).then(|| "resources: not measured".into());
    }
    let cpu = total_cpu(resources.iter().map(|r| r.cpu_percent));
    let mem = resources.iter().map(|r| r.rss_bytes);
    let mut line = format!(
        "{} · {}, each counted once",
        cpu_mem(cpu, mem.fold(0, u64::saturating_add)),
        plural(resources.len(), "hosting process", "hosting processes")
    );
    if let Some([one, five, fifteen]) = snapshot.load_average {
        line += &format!(" · load {one:.2} {five:.2} {fifteen:.2}");
    }
    Some(line)
}

/// Each home's sessions, or why there are none.
fn agent_lines(view: &View<'_>, at_ms: u64) -> Vec<String> {
    let home = ttam_core::settings::user_home()
        .ok()
        .map(|path| path.to_string_lossy().into_owned());
    let mut lines = Vec::new();
    if view.s.generation == 0 {
        lines.extend([String::new(), "Waiting for the first collection.".into()]);
    } else if view.s.agents.is_empty() {
        lines.extend([String::new(), no_sessions()]);
    }
    for row in &view.rows {
        match row {
            Row::Group(group) => lines.extend([String::new(), group_line(view, group)]),
            Row::Agent(a) => {
                let agent = once_agent(view, a, at_ms, home.as_deref());
                lines.push(format!("  {}{agent}", tree_prefix(a)));
            }
            // The group's title lists every host.
            Row::Host(..) | Row::Gap => {}
        }
    }
    lines
}

fn group_line(view: &View<'_>, group: &GroupRow) -> String {
    let mut parts = vec![
        group_title(group.provider, &group.profile),
        plural(group.sessions, "session", "sessions"),
    ];
    if group.subagents > 0 {
        parts.push(plural(group.subagents, "subagent", "subagents"));
    }
    for key in &group.hosts {
        let host = view.host(*key);
        parts.push(format!("host {}", key.pid));
        parts.extend(host.usage.map(|r| cpu_mem(r.cpu_percent, r.rss_bytes)));
        parts.push(plural(host.threads, "thread", "threads"));
    }
    parts.join(" · ")
}

fn usage_lines(snapshot: &Snapshot, at_ms: u64) -> Vec<String> {
    let at_ms = snapshot.usage_at_ms.unwrap_or(at_ms);
    if snapshot.account_usage.is_empty() {
        return vec![String::new(), "Usage:".into(), "  no readings".into()];
    }
    let usage = blocks::once_usage(&snapshot.account_usage, &snapshot.homes, at_ms);
    let title = "Usage, with the time to each reset (`ttam usage` says more):";
    let mut lines = vec![String::new(), title.into()];
    lines.extend(usage.lines().map(|line| format!("  {line}")));
    lines
}

fn event_lines(snapshot: &Snapshot, at_ms: u64) -> Vec<String> {
    let events = sorted_events(snapshot);
    if events.is_empty() {
        return Vec::new();
    }
    let events = &events[..events.len().min(EVENTS_MAX)];
    let mut lines = vec![String::new(), "Events (newest first):".into()];
    let texts = event_segs(events, at_ms, Theme::new(Palette::Mono), 0, usize::MAX);
    for (event, segs) in events.iter().zip(texts) {
        // Drop the right-aligned age cell; print it as a readable age.
        let text: String = segs.into_iter().skip(1).map(|s| s.text).collect();
        let ago = age(at_ms.saturating_sub(event.at_ms));
        lines.push(format!("  {ago:>4} ago {}", text.trim()));
    }
    lines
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
    if let Some(surface) = view.row_surface(row.index) {
        parts.push(format!("surface {surface}"));
    }
    match view.owned(row.index) {
        Owned::Own(resource) => {
            parts.push(format!("pid {}", agent.owner.pid));
            if let Some(r) = resource {
                parts.push(cpu_mem(r.cpu_percent, r.rss_bytes));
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
