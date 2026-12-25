//! Derive events, timelines and output totals from the sessions in each snapshot.

use super::{HOUR, MIN, fnv};
use crate::model::*;

/// What a TTAM that has run for five hours knows of the past: the last hour of
/// each row, and as events each row that began since, each wait and stop in
/// those hours, and three sessions that ended.
pub(super) fn fill(s: &mut Snapshot, now: u64) {
    let opened = now.saturating_sub(5 * HOUR);
    s.events.clear();
    for agent in &mut s.agents {
        agent.timeline = last_hour(agent, now);
        agent.usage.output_last_hour = None;
        agent.usage.output_counted_since_ms = agent
            .usage
            .output_since_start
            .map(|_| opened.max(agent.started_at_ms.unwrap_or(0)));
        let mut push = |at_ms, kind, waiting_for, failure| {
            s.events.push(Event {
                at_ms,
                kind,
                provider: agent.provider,
                home_id: agent.home_id.clone(),
                row_id: agent.id.clone(),
                name: agent.name.clone(),
                waiting_for,
                failure,
                model: agent.model.clone(),
                effort: agent.effort.clone(),
            });
        };
        if let Some(at) = agent.started_at_ms.filter(|&at| at >= opened) {
            push(at, EventKind::Started, None, None);
        }
        for stretch in &agent.timeline {
            if let Some(kind) = EventKind::for_activity(stretch.activity) {
                let failure = if kind == EventKind::Failed && agent.timeline.last() == Some(stretch)
                {
                    agent.failure
                } else {
                    None
                };
                push(stretch.since_ms, kind, stretch.waiting_for, failure);
            }
        }
    }
    use Activity::{Idle, Working};
    // Of those that ended in the last hour: the folder, the states since so
    // many minutes ago, and the output.
    type Hour = (&'static str, &'static [(Activity, u64)], u64);
    let ended: [(_, _, _, _, _, Option<Hour>); 3] = [
        // An idle ACP session that agy let go. It never reported a model.
        (
            9 * MIN,
            Provider::Antigravity,
            "Draft the tile format notes",
            None,
            None,
            Some((
                "~/Projects/atlas",
                &[(Working, 52), (Idle, 44), (Working, 31), (Idle, 24)],
                3_100,
            )),
        ),
        (
            15 * MIN,
            Provider::Claude,
            "Lint the workspace",
            Some("claude-sonnet-5-5"),
            Some("medium"),
            Some(("~/Dev/tools", &[(Working, 26), (Idle, 17)], 2_400)),
        ),
        (
            2 * HOUR + 18 * MIN,
            Provider::Codex,
            "Nightly import",
            Some("gpt-6.1-sol"),
            Some("high"),
            None,
        ),
    ];
    s.ended_sessions.clear();
    for (age, provider, name, model, effort, hour) in ended {
        let Some(home) = s.homes.iter().find(|home| home.provider == provider) else {
            continue;
        };
        let row_id = name.to_lowercase().replace(' ', "-");
        if let Some((project, states, wrote)) = hour {
            let begun = now.saturating_sub(states[0].1 * MIN);
            s.ended_sessions.push(EndedSession {
                row_id: row_id.clone(),
                provider,
                home_id: home.id.clone(),
                name: name.into(),
                project: Some(project.into()),
                worktree_of: None,
                last_seen_ms: now.saturating_sub(age),
                timeline: states
                    .iter()
                    .map(|&(activity, ago)| Stretch::new(activity, now.saturating_sub(ago * MIN)))
                    .collect(),
                output_last_hour: Some(wrote),
                output_counted_since_ms: Some(begun),
            });
        }
        s.events.push(Event {
            at_ms: now.saturating_sub(age),
            kind: EventKind::Ended,
            provider,
            home_id: home.id.clone(),
            name: name.into(),
            row_id,
            waiting_for: None,
            failure: None,
            model: model.map(Into::into),
            effort: effort.map(Into::into),
        });
    }
    // Newest first, as the collector stores them.
    s.events.sort_by_key(|event| std::cmp::Reverse(event.at_ms));
    // A row that worked in the hour wrote its output there. A child row comes
    // after its parent.
    for index in (0..s.agents.len()).rev() {
        let agent = &mut s.agents[index];
        let Some(out) = agent.usage.output_since_start else {
            continue;
        };
        let worked = agent
            .timeline
            .iter()
            .any(|s| s.activity == Activity::Working);
        let below = agent.usage.output_last_hour.unwrap_or(0);
        let wrote = below + if worked { out } else { 0 };
        agent.usage.output_last_hour = Some(wrote);
        let parent = agent.parent_id.clone();
        if let Some(parent) = s.agents.iter_mut().find(|a| Some(&a.id) == parent.as_ref()) {
            *parent.usage.output_last_hour.get_or_insert(0) += wrote;
        }
    }
    for account in &mut s.account_usage {
        let home = &account.home_id;
        let open = s.agents.iter().filter(|a| a.parent_id.is_none());
        let open = open.map(|a| (&a.home_id, &a.id, a.usage.output_last_hour));
        let ended = s.ended_sessions.iter();
        let ended = ended.map(|e| (&e.home_id, &e.row_id, e.output_last_hour));
        let wrote: Vec<_> = open
            .chain(ended)
            .filter(|(at, ..)| *at == home)
            .filter_map(|(_, id, wrote)| Some((id.as_str(), wrote?)))
            .collect();
        account.output = (!wrote.is_empty()).then(|| AccountOutput::new(wrote, opened));
    }
}

/// What a row did before its present state: turns, with an idle time between
/// them or, where the provider records it, a wait for an answer. The demo's
/// TTAM has run for hours, so it goes back an hour or to the row's start.
fn last_hour(agent: &Agent, now: u64) -> Vec<Stretch> {
    use Activity::{Idle, Waiting, Working};
    let first = agent
        .started_at_ms
        .unwrap_or(0)
        .max(now.saturating_sub(HOUR));
    let mut since_ms = agent.activity_since_ms.unwrap_or(first);
    let mut activity = agent.activity;
    let mut stretches = vec![Stretch {
        activity,
        since_ms,
        waiting_for: agent.waiting_for,
    }];
    let mut requests = [WaitingFor::Approval, WaitingFor::Question].into_iter();
    let waits = matches!(agent.provider, Provider::Claude | Provider::Grok);
    let mut dice = fnv(&agent.id);
    while since_ms > first {
        dice = fnv(&dice.to_string());
        let (before, minutes) = match activity {
            Working if waits && dice.is_multiple_of(3) => (Waiting, 1 + dice / 3 % 5),
            Working => (Idle, 1 + dice / 3 % 7),
            _ => (Working, 3 + dice / 3 % 11),
        };
        activity = before;
        since_ms = since_ms.saturating_sub(minutes * MIN).max(first);
        stretches.push(Stretch {
            activity,
            since_ms,
            waiting_for: if activity == Waiting {
                requests.next()
            } else {
                None
            },
        });
    }
    stretches.reverse();
    stretches
}
