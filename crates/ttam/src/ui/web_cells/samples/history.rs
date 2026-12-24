use super::{agent, put};
use ttam_core::demo::{FROZEN_NOW_MS as NOW, HOME, snapshot_at};
use ttam_core::model::{
    AccountOutput, AccountUsage, Activity, Provider, SessionOutput, Snapshot, TurnFailure,
};

/// Pauses of every kind: open and over, before the hour and at the scan, one
/// that a gap ended, shorter than a second, several at once, and three alike
/// in length and end; a row whose hour TTAM knows nothing of and a session
/// that ended.
pub(super) fn paused() -> Snapshot {
    use Activity::{Failed, Idle, Suspended, Unknown, Waiting, Working};
    use ttam_core::model::Stretch;
    let mut s = snapshot_at(NOW);
    // Milliseconds before the scan.
    let states: &[&[(u64, Activity)]] = &[
        &[
            (4_000_000, Waiting),
            (3_000_000, Unknown),
            (700_000, Waiting),
            (400_000, Unknown),
        ],
        &[(5_000_000, Suspended)],
        &[
            (800_000, Waiting),
            (739_000, Working),
            (1_200, Waiting),
            (700, Working),
        ],
        &[
            (3_600_500, Waiting),
            (3_599_500, Idle),
            (700_000, Waiting),
            (400_000, Suspended),
            (100_000, Idle),
        ],
        &[(60_000, Working), (0, Waiting)],
        &[
            (3_600_000, Waiting),
            (3_600_000, Working),
            (900_000, Waiting),
            (600_000, Working),
        ],
        &[(700_000, Waiting), (400_000, Idle), (0, Working)],
        &[(900_000, Waiting), (600_000, Working), (61_000, Waiting)],
        // Both totals must distinguish a fraction of a second from zero.
        &[
            (600_500, Suspended),
            (600_000, Idle),
            (1_150, Working),
            (800, Waiting),
            (300, Suspended),
        ],
        &[
            (800_000, Failed),
            (650_000, Working),
            (500_000, Failed),
            (300_000, Unknown),
            (0, Failed),
        ],
        &[],
    ];
    s.agents.truncate(states.len());
    for (agent, states) in s.agents.iter_mut().zip(states) {
        let stretch = |&(ago, activity)| Stretch::new(activity, NOW - ago);
        agent.timeline = states.iter().map(stretch).collect();
        put(
            agent,
            agent.timeline.last().map_or(Unknown, |last| last.activity),
        );
    }
    s.agents[0].usage.output_last_hour = Some(1);
    s.agents[0].usage.output_counted_since_ms = None;
    s.agents[0].project = Some(format!("{HOME}/notes"));
    s.agents[0].worktree_of = Some(format!("{HOME}/Projects/notes"));
    s.agents[1].project = None;
    s.agents[2].worktree_of = Some(format!("{HOME}/Projects/api"));
    s.agents[2].branch = None;
    s.agents[9].failure = Some(TurnFailure::UsageLimit);
    s.agents[9].activity_since_ms = Some(NOW);
    let past = &mut s.ended_sessions[0];
    past.timeline = [(500_000, Failed), (300_000, Working), (200_000, Failed)]
        .map(|(ago, activity)| Stretch::new(activity, past.last_seen_ms - ago))
        .into();
    s
}

/// Sessions of one folder in two spellings and in a worktree, of a folder
/// below it and of none; with equal times, an hour not known, no tokens
/// counted, a subagent in another home and two that name each other parent.
/// Others ended, in two of these folders, in one that has none left and in
/// none, before the hour that is shown and after.
pub(super) fn worked() -> Snapshot {
    use Activity::{Idle, Unknown, Waiting, Working};
    use ttam_core::model::{EndedSession, Stretch};
    type Session = (
        Option<&'static str>,
        &'static [(u64, Activity)],
        Option<(u64, u64)>,
    );
    // Its folder, its states since so many minutes, and the tokens it wrote in
    // how many of them.
    let sessions: [Session; 11] = [
        (
            Some("C:\\src\\app"),
            &[(50, Working), (20, Idle)],
            Some((9_000, 40)),
        ),
        (Some("c:/src/app/"), &[(30, Waiting), (25, Working)], None),
        (Some("/w/fix"), &[(60, Idle)], Some((0, 60))),
        (
            Some("/src/b"),
            &[(20, Working), (10, Idle)],
            Some((1_000, 20)),
        ),
        (
            Some("/src/a"),
            &[(20, Working), (10, Idle)],
            Some((1_000, 20)),
        ),
        (
            Some("/src/c"),
            &[(20, Working), (10, Waiting)],
            Some((1_000, 20)),
        ),
        (Some("/src/idle"), &[(60, Idle)], None),
        (Some("/src/unknown"), &[(60, Unknown)], Some((9_500, 5))),
        (None, &[(60, Unknown)], None),
        (None, &[(60, Unknown), (1, Working)], None),
        (Some("/src/app/docs"), &[(10, Working)], Some((100, 9))),
    ];
    // The same of those that ended so many minutes ago, the latest first.
    let ended: [(u64, Session); 6] = [
        (3, (Some("/src/gone"), &[(4, Working)], Some((70, 59)))),
        (
            7,
            (
                Some("C:\\src\\app"),
                &[(65, Idle), (61, Working), (9, Waiting)],
                Some((3_000, 60)),
            ),
        ),
        (8, (Some("/w/gone"), &[(30, Working), (20, Idle)], None)),
        (12, (None, &[(70, Unknown)], None)),
        (12, (Some("/src/c"), &[(12, Working)], Some((0, 12)))),
        (60, (Some("/src/over"), &[(80, Working)], None)),
    ];
    let mut s = snapshot_at(NOW);
    s.agents.truncate(sessions.len());
    let homes = [s.agents[0].home_id.clone(), "another".into()];
    let ago = |minutes: u64| NOW - minutes * 60_000;
    let stretch = |&(minutes, activity): &(u64, Activity)| Stretch::new(activity, ago(minutes));
    let session = |(at, (last, (folder, states, wrote))): (usize, (u64, Session))| EndedSession {
        row_id: format!("ended {at}"),
        provider: Provider::Claude,
        home_id: homes[0].clone(),
        name: format!("ended {at}"),
        project: folder.map(Into::into),
        worktree_of: (folder == Some("/w/gone")).then(|| "/src/gone".into()),
        last_seen_ms: ago(last),
        timeline: states.iter().map(stretch).collect(),
        output_last_hour: wrote.map(|(tokens, _)| tokens),
        output_counted_since_ms: wrote.map(|(_, minutes)| ago(minutes)),
    };
    for (agent, (folder, states, wrote)) in s.agents.iter_mut().zip(sessions) {
        agent.project = folder.map(Into::into);
        agent.worktree_of = None;
        agent.home_id.clone_from(&homes[0]);
        agent.parent_id = None;
        agent.timeline = states.iter().map(stretch).collect();
        let last = agent.timeline.last().unwrap();
        agent.activity_since_ms = Some(last.since_ms);
        put(agent, last.activity);
        agent.usage.output_last_hour = wrote.map(|(tokens, _)| tokens);
        agent.usage.output_counted_since_ms = wrote.map(|(_, minutes)| ago(minutes));
    }
    s.agents[2].worktree_of = Some("/src/a".into());
    // Below a session of its own home, and below one of another.
    s.agents[6].parent_id = Some(s.agents[3].id.clone());
    s.agents[7].home_id.clone_from(&homes[1]);
    s.agents[7].parent_id = Some(s.agents[3].id.clone());
    s.agents[8].parent_id = Some(s.agents[9].id.clone());
    s.agents[9].parent_id = Some(s.agents[8].id.clone());
    s.ended_sessions = ended.into_iter().enumerate().map(session).collect();
    s
}

/// Accounts and who wrote on them: one with three homes, of which one is not
/// counted, and more sessions than are named, one with the most that are, of which three wrote the same, one
/// on which nothing was written, one where that is not counted, and one with a
/// session that is only on it with a part.
pub(super) fn written() -> Snapshot {
    let mut s = worked();
    s.agents[0].name =
        "\u{202b} A \u{202e}name\u{7}that\u{2066} is\u{61c} c\u{200f}ut, with 漢字漢字 ".into();
    s.ended_sessions[0].name = "\u{85}c\u{202e}ut off long ago in a home".into();
    s.agents[3].name = "zeta, last by name".into();
    let open = s.agents.iter().map(|agent| agent.id.clone());
    let ended = s.ended_sessions.iter().map(|one| one.row_id.clone());
    let (open, ended): (Vec<_>, Vec<_>) = (open.collect(), ended.collect());
    let output = |minutes: u64, wrote: &[(&String, u64)]| {
        let sessions: Vec<_> = wrote
            .iter()
            .map(|&(id, tokens)| SessionOutput {
                row_id: id.clone(),
                output_last_hour: tokens,
            })
            .collect();
        Some(AccountOutput {
            output_last_hour: wrote.iter().map(|(_, tokens)| tokens).sum(),
            output_counted_since_ms: NOW - minutes * 60_000,
            sessions,
        })
    };
    let first = [(&open[0], 52_300), (&open[1], 90), (&ended[0], 7)];
    let second = [(&ended[1], 9_000), (&ended[2], 400), (&open[0], 400)];
    let four = [
        (&open[3], 40),
        (&open[4], 40),
        (&ended[3], 40),
        (&open[5], 2),
    ];
    let template = &s.account_usage[0];
    let account = |home: &str, same: Option<&str>, output| AccountUsage {
        home_id: home.into(),
        profile: home.into(),
        same_account: same.map(Into::into),
        output,
        ..template.clone()
    };
    s.account_usage = vec![
        account("one", Some("one"), output(300, &first)),
        account("another", Some("one"), output(20, &second)),
        account("a third", Some("one"), None),
        account("four", None, output(50, &four)),
        account("nothing", None, output(5, &[])),
        account("uncounted", None, None),
        account("borrowed", None, output(59, &[(&open[0], 1_234)])),
    ];
    s
}

/// Hosts whose agents have been idle for exactly an hour and for just less,
/// that have several which are idle, wait or work together, with a time that is
/// not known, or none; one whose subagent is listed before it, two that use the
/// same, a rate not known, and a helper of no provider.
pub(super) fn hosts() -> Snapshot {
    use Activity::{Idle, Suspended, Waiting, Working};
    const HOUR: u64 = 3_600_000;
    let mut s = snapshot_at(NOW);
    let mut child = agent(&mut s, "agy-atlas-reviewer").clone();
    s.agents.retain(|agent| agent.parent_id.is_none());
    // Milliseconds before the scan.
    let hosts: [&[(Activity, Option<u64>)]; 7] = [
        &[(Idle, Some(HOUR))],
        &[(Idle, Some(HOUR - 1))],
        &[(Idle, Some(5 * HOUR)), (Idle, None)],
        &[
            (Idle, Some(5 * HOUR)),
            (Idle, Some(2 * HOUR)),
            (Idle, Some(9 * HOUR)),
        ],
        &[(Working, Some(2 * HOUR)), (Waiting, Some(60_000))],
        &[(Working, None), (Working, Some(90_000))],
        &[(Suspended, Some(25 * HOUR))],
    ];
    let mut agents = s.agents.iter_mut();
    for (host, states) in s.resources.iter().zip(hosts) {
        for (&(activity, ago), agent) in states.iter().zip(&mut agents) {
            agent.owner = host.owner;
            put(agent, activity);
            agent.activity_since_ms = ago.map(|ago| NOW - ago);
            agent.started_at_ms = Some(NOW - 48 * HOUR);
        }
    }
    child.owner = s.agents.last().unwrap().owner;
    put(&mut child, Idle);
    s.agents.insert(0, child);
    let rates = [Some(312.5), Some(0.03), Some(2.5), Some(2.5), None];
    for (host, rate) in s.resources.iter_mut().zip(rates) {
        host.cpu_percent = rate;
    }
    for host in &mut s.resources[2..4] {
        host.rss_bytes = 300 << 20;
    }
    s.resources[0].cpu_history = (0..14).map(|n| 900.0 - 50.0 * n as f32).collect();
    s.helpers[0].provider = None;
    s.helpers[0].detail = None;
    s
}
