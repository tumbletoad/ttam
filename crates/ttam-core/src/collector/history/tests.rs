use super::*;
use crate::collector::hosts;
use crate::output::tests::Records;
use crate::providers::t3_code::T3Code;

#[test]
fn only_the_live_terminal_keeps_two_hundred_events() {
    let agents = crate::demo::snapshot().agents;
    for (terminal, limit) in [(false, 30), (true, 200)] {
        let mut history = History {
            terminal,
            ..History::default()
        };
        for tick in 0..=205 {
            history.observe(
                &agents[..tick % 2],
                tick as u64,
                false,
                &Held::default(),
                &Paused::default(),
            );
        }
        let events = history.events();
        assert_eq!(events.len(), limit);
        assert_eq!(events[0].at_ms, 205);
        assert_eq!(events[limit - 1].at_ms, 206 - limit as u64);
    }
}

#[test]
fn a_held_home_keeps_its_rows_without_events_until_it_is_read() {
    let agents = crate::demo::snapshot().agents;
    let row = &agents[0];
    let held = Held {
        homes: HashSet::from([row.home_id.clone()]),
        ..Held::default()
    };
    let others: Vec<_> = agents
        .iter()
        .filter(|a| a.home_id != row.home_id)
        .cloned()
        .collect();
    assert!(!others.is_empty());
    let mut history = History::default();
    history.observe(&agents, 1, false, &Held::default(), &Paused::default());
    history.observe(&others, 2, false, &held, &Paused::default());
    // A gap records nothing and still keeps what the held home showed.
    history.observe(&others, 3, true, &held, &Paused::default());
    assert!(history.events().is_empty(), "{:?}", history.events());
    history.observe(&agents, 4, false, &Held::default(), &Paused::default());
    assert!(history.events().is_empty(), "{:?}", history.events());
    history.observe(&others, 5, false, &Held::default(), &Paused::default());
    let events = history.events();
    assert!(events.iter().all(|e| e.kind == EventKind::Ended));
    let ended: HashSet<_> = events.iter().map(|e| e.row_id.clone()).collect();
    let expected: HashSet<_> = agents
        .iter()
        .filter(|a| a.home_id == row.home_id)
        .map(|a| a.id.clone())
        .collect();
    assert_eq!(ended, expected);
}

/// A state is dated by its provider's record, else by the pass that saw
/// it begin.
#[test]
fn a_state_began_when_its_provider_says_or_a_pass_saw_it_begin() {
    let none = (Held::default(), Paused::default());
    let mut history = History::default();
    let mut pass = |at_ms: u64, gap: bool, activity: Activity, recorded: Option<u64>| {
        let mut rows = crate::demo::snapshot().agents;
        rows.truncate(1);
        rows[0].activity = activity;
        rows[0].activity_since_ms = recorded;
        history.observe(&rows, at_ms, gap, &none.0, &none.1);
        history.date(&mut rows);
        rows[0].activity_since_ms
    };
    use Activity::{Idle, Unknown, Waiting, Working};
    assert_eq!(pass(100, false, Working, None), None, "already so");
    assert_eq!(pass(200, false, Working, None), None);
    assert_eq!(pass(300, false, Waiting, None), Some(300));
    assert_eq!(pass(400, false, Waiting, None), Some(300));
    assert_eq!(pass(500, false, Waiting, Some(290)), Some(290));
    assert_eq!(pass(600, false, Waiting, None), Some(290));
    assert_eq!(pass(700, false, Working, Some(650)), Some(650));
    assert_eq!(pass(800, false, Working, Some(790)), Some(790), "anew");
    assert_eq!(pass(900, false, Idle, Some(5_000)), Some(900), "to come");
    assert_eq!(pass(1_000, false, Unknown, None), None);
    assert_eq!(pass(1_100, false, Idle, None), None, "maybe before");
    assert_eq!(pass(1_200, false, Working, None), Some(1_200));
    assert_eq!(pass(90_000, true, Working, None), None, "after a gap");
    assert_eq!(pass(90_100, false, Working, None), None);
    assert_eq!(pass(90_200, false, Idle, None), Some(90_200));
    assert_eq!(pass(80_000, false, Idle, None), None, "the clock went back");
    assert_eq!(pass(80_100, false, Working, None), Some(80_100));
}

/// The first row of the demo after passes that read it as each of
/// `passes`: when, after a gap or not, its activity and its record of it.
fn after_passes(passes: &[(u64, bool, Activity, Option<u64>)]) -> Snapshot {
    after_turns(
        passes
            .iter()
            .map(|&(at_ms, gap, activity, recorded)| (at_ms, gap, activity, recorded, None)),
    )
}

fn after_turns(
    passes: impl IntoIterator<Item = (u64, bool, Activity, Option<u64>, Option<String>)>,
) -> Snapshot {
    let mut history = History::default();
    let mut snapshot = Snapshot::empty();
    snapshot
        .agents
        .push(crate::demo::snapshot().agents.remove(0));
    for (at_ms, gap, activity, recorded, error_id) in passes {
        snapshot.captured_at_ms = at_ms;
        snapshot.agents[0].activity = activity;
        snapshot.agents[0].activity_since_ms = recorded;
        snapshot.agents[0].error_id = error_id;
        history.record(
            &mut snapshot,
            &HashMap::new(),
            gap,
            Held::default(),
            &Paused::default(),
        );
    }
    snapshot
}

fn stretches(snapshot: &Snapshot) -> Vec<(Activity, u64)> {
    let stretches = snapshot.agents[0].timeline.iter();
    stretches.map(|s| (s.activity, s.since_ms)).collect()
}

fn timeline_of(passes: &[(u64, bool, Activity, Option<u64>)]) -> Vec<(Activity, u64)> {
    stretches(&after_passes(passes))
}

#[test]
fn each_wait_keeps_its_own_request_when_the_session_resumes_and_ends() {
    use Activity::{Unknown, Waiting, Working};
    use WaitingFor::{Approval, Question};
    let mut history = History::default();
    let mut snapshot = Snapshot::empty();
    snapshot
        .agents
        .push(crate::demo::snapshot().agents.remove(0));
    for (at, activity, since, request) in [
        (160, Waiting, 150, Some(Approval)),
        (170, Waiting, 150, Some(Question)),
        (180, Waiting, 150, None),
        (200, Waiting, 150, Some(Approval)),
        (400, Waiting, 350, None),
        (500, Waiting, 350, Some(Question)),
        (600, Working, 520, None),
    ] {
        snapshot.captured_at_ms = at;
        let agent = &mut snapshot.agents[0];
        agent.activity = activity;
        agent.activity_since_ms = Some(since);
        agent.waiting_for = request;
        history.record(
            &mut snapshot,
            &HashMap::new(),
            false,
            Held::default(),
            &Paused::default(),
        );
        let current = snapshot.agents[0].timeline.last().unwrap();
        assert_eq!((current.since_ms, current.waiting_for), (since, request));
    }
    let hour = &snapshot.agents[0].timeline;
    assert_eq!(
        hour.iter()
            .map(|s| (s.activity, s.since_ms, s.waiting_for))
            .collect::<Vec<_>>(),
        [
            (Waiting, 150, Some(Approval)),
            (Unknown, 200, None),
            (Waiting, 350, Some(Question)),
            (Working, 520, None)
        ]
    );
    let hour = hour.clone();
    snapshot.agents.clear();
    snapshot.captured_at_ms = 700;
    history.record(
        &mut snapshot,
        &HashMap::new(),
        false,
        Held::default(),
        &Paused::default(),
    );
    assert_eq!(snapshot.ended_sessions[0].timeline, hour);
}

#[test]
fn events_keep_the_row_and_reason_observed_at_each_transition() {
    let mut history = History::default();
    let mut s = Snapshot::empty();
    let mut agent = crate::demo::snapshot().agents.remove(0);
    agent.name = "deploy: failed".into();
    agent.activity_since_ms = None;
    agent.error_id = None;
    for (i, activity) in [
        Activity::Idle,
        Activity::Waiting,
        Activity::Working,
        Activity::Failed,
        Activity::Suspended,
    ]
    .into_iter()
    .enumerate()
    {
        s.captured_at_ms = 100 * (1 + i as u64);
        agent.activity = activity;
        agent.waiting_for = (activity == Activity::Waiting).then_some(WaitingFor::Question);
        agent.failure = (activity == Activity::Failed).then_some(TurnFailure::RateLimit);
        s.agents = vec![agent.clone()];
        history.record(
            &mut s,
            &HashMap::new(),
            false,
            Held::default(),
            &Paused::default(),
        );
    }
    s.agents.clear();
    s.captured_at_ms = 600;
    history.record(
        &mut s,
        &HashMap::new(),
        false,
        Held::default(),
        &Paused::default(),
    );
    let events: Vec<_> = s
        .events
        .iter()
        .map(|event| {
            assert_eq!(event.row_id, agent.id);
            assert_eq!(event.home_id, agent.home_id);
            assert_eq!(event.provider, agent.provider);
            assert_eq!(event.name, "deploy: failed");
            (event.kind, event.waiting_for, event.failure)
        })
        .collect();
    assert_eq!(
        events,
        [
            (EventKind::Ended, None, None),
            (EventKind::Suspended, None, None),
            (EventKind::Failed, None, Some(TurnFailure::RateLimit)),
            (EventKind::Waiting, Some(WaitingFor::Question), None),
        ]
    );
}

#[test]
fn two_questions_or_errors_on_successive_passes_are_two() {
    use Activity::{Failed, Idle, Unknown, Waiting, Working};
    for calls in [Waiting, Failed] {
        let snapshot = after_passes(&[
            (100, false, Idle, Some(10)),
            (200, false, calls, Some(150)),
            (300, false, calls, None),
            (400, false, calls, Some(350)),
            (500, false, calls, Some(350)),
            (600, false, Working, Some(520)),
        ]);
        assert_eq!(
            stretches(&snapshot),
            [
                (Idle, 10),
                (calls, 150),
                (Unknown, 300),
                (calls, 350),
                (Working, 520),
            ]
        );
        let events: Vec<_> = snapshot.events.iter().map(|e| (e.kind, e.at_ms)).collect();
        let kind = if calls == Waiting {
            EventKind::Waiting
        } else {
            EventKind::Failed
        };
        assert_eq!(events, [(kind, 400), (kind, 200)]);
        assert_eq!(snapshot.calls, 2);
    }
}

#[test]
fn an_error_that_ends_a_turn_is_an_event_and_the_end_of_a_wait() {
    use Activity::{Failed, Waiting, Working};
    let snapshot = after_passes(&[
        (100, false, Waiting, Some(50)),
        (200, false, Failed, Some(150)),
        (300, false, Failed, Some(150)),
        (400, false, Working, Some(350)),
    ]);
    let expected = [(Waiting, 50), (Failed, 150), (Working, 350)];
    assert_eq!(stretches(&snapshot), expected);
    let events: Vec<_> = snapshot.events.iter().map(|e| (e.at_ms, e.kind)).collect();
    assert_eq!(events, [(200, EventKind::Failed)]);
}

/// A dialog, or a pass that could not read a transcript to its end, comes
/// between two passes that show one error. The next turn's is another.
#[test]
fn an_error_is_one_event_however_often_the_row_comes_back_to_it() {
    use Activity::{Failed, Idle, Suspended, Waiting};
    let snapshot = after_passes(&[
        // A dialog closed after the error, before TTAM read of it.
        (170, false, Idle, Some(160)),
        (200, false, Failed, Some(150)),
        (300, false, Idle, Some(250)),
        (400, false, Failed, Some(150)),
        (500, false, Waiting, Some(450)),
        (600, false, Failed, Some(150)),
        (700, false, Suspended, None),
        (800, false, Failed, Some(150)),
        (1000, false, Idle, Some(950)),
        (1100, false, Failed, Some(940)),
        // Turns that failed between two passes. A date in whole seconds can
        // be before the last pass.
        (1200, false, Failed, Some(1050)),
        (1300, false, Failed, Some(1250)),
        (1400, false, Failed, None),
        (1500, false, Idle, None),
        (1600, false, Failed, None),
    ]);
    let events: Vec<_> = snapshot.events.iter().rev().map(|e| e.at_ms).collect();
    assert_eq!(events, [200, 500, 700, 1100, 1200, 1300, 1600]);
}

/// Codex dates the end of a turn in whole seconds, or not at all.
#[test]
fn turns_that_failed_in_one_second_are_an_event_each() {
    use Activity::{Failed, Suspended, Working};
    let passes = [
        (1100, Working, Some(1000), None),
        (1200, Failed, Some(1000), Some("a")),
        (1300, Working, Some(1000), None),
        (1400, Failed, Some(1000), Some("b")),
        (1500, Failed, Some(1000), Some("c")),
        (1600, Suspended, None, None),
        (1700, Failed, Some(1000), Some("c")),
        (1800, Failed, None, Some("d")),
        (1900, Suspended, None, None),
        (2000, Failed, None, Some("d")),
        (2100, Failed, Some(2000), Some("e")),
        // The thread went back to its first turn.
        (2200, Failed, Some(1000), Some("a")),
    ];
    let snapshot = after_turns(passes.map(|(at_ms, activity, recorded, id)| {
        (at_ms, false, activity, recorded, id.map(str::to_owned))
    }));
    let events: Vec<_> = snapshot.events.iter().rev().map(|e| e.at_ms).collect();
    assert_eq!(events, [1200, 1400, 1500, 1600, 1800, 1900, 2100]);
}

#[test]
fn a_question_seen_for_one_instant_stays_in_the_history() {
    use Activity::{Unknown, Waiting, Working};
    for date in [Some(90), Some(200)] {
        // The first date can be even earlier than the scan that saw
        // work. Only the scan at 200 can attest to the first question.
        let first = [(100, false, Working, Some(50)), (200, false, Waiting, date)];
        for next in [201, 202, 250] {
            let mut passes = first.to_vec();
            passes.extend([
                (next, false, Waiting, Some(next)),
                (next, false, Waiting, Some(next)),
                (400, false, Working, Some(350)),
            ]);
            let snapshot = after_passes(&passes);
            let mut expected = vec![(Working, 50), (Waiting, 200)];
            if next > 201 {
                expected.push((Unknown, 201));
            }
            expected.extend([(Waiting, next), (Working, 350)]);
            assert_eq!(stretches(&snapshot), expected);
            assert_eq!(snapshot.calls, 2);
            assert_eq!(snapshot.events.len(), 2);
        }
    }
}

#[test]
fn only_a_question_dated_between_scans_splits_a_wait() {
    use Activity::{Unknown, Waiting};
    for date in [None, Some(30), Some(50), Some(80), Some(100), Some(201)] {
        let passes = [(100, false, Waiting, Some(50)), (200, false, Waiting, date)];
        let snapshot = after_passes(&passes);
        let start = date.unwrap_or(50).min(50);
        assert_eq!(stretches(&snapshot), [(Waiting, start)], "{date:?}");
        assert!(snapshot.events.is_empty(), "{date:?}");
    }
    // Without a date for the first question, do not assume there were two.
    let passes = [
        (100, false, Waiting, None),
        (200, false, Waiting, Some(150)),
    ];
    let undated = after_passes(&passes);
    assert_eq!(stretches(&undated), [(Waiting, 100)]);
    assert!(undated.events.is_empty());

    let passes = [
        (100, false, Waiting, Some(50)),
        (200, false, Waiting, Some(200)),
    ];
    assert_eq!(
        timeline_of(&passes),
        [(Waiting, 50), (Unknown, 100), (Waiting, 200)]
    );
}

#[test]
fn a_timeline_joins_what_passes_saw_with_what_the_provider_records() {
    use Activity::{Idle, Unknown, Waiting, Working};
    let mut passes = vec![(100, false, Working, None), (200, false, Working, Some(50))];
    assert_eq!(
        timeline_of(&passes),
        [(Working, 50)],
        "before the first pass"
    );
    passes.push((300, false, Waiting, None));
    passes.push((400, false, Waiting, Some(290)));
    assert_eq!(
        timeline_of(&passes)[1..],
        [(Waiting, 300)],
        "as it was read"
    );
    // One turn after another is one time of work.
    passes.push((500, false, Working, Some(450)));
    passes.push((600, false, Working, Some(590)));
    passes.push((700, false, Unknown, None));
    passes.push((800, false, Working, Some(650)));
    passes.push((900, false, Idle, Some(870)));
    assert_eq!(
        timeline_of(&passes)[2..],
        [(Working, 450), (Unknown, 700), (Working, 800), (Idle, 870)]
    );
}

/// A Codex thread that a new process resumed was idle, or in a turn that
/// its old process left open, long before.
#[test]
fn a_row_did_nothing_before_its_agent_started() {
    let mut history = History::default();
    let mut rows = crate::demo::snapshot().agents;
    rows.truncate(1);
    rows[0].activity = Activity::Idle;
    rows[0].activity_since_ms = Some(1_000);
    rows[0].started_at_ms = Some(50_000);
    history.observe(&rows, 60_000, false, &Held::default(), &Paused::default());
    history.date(&mut rows);
    assert_eq!(rows[0].timeline[0].since_ms, 50_000);
}

/// Passes at any pace, with dates old and new, the clock set back and the
/// machine asleep: what was known up to a pass stays, and each stretch
/// begins after the one before it and not after the pass.
#[test]
fn no_pass_changes_what_earlier_ones_read() {
    use Activity::{Idle, Unknown, Waiting, Working};
    let mut random = 7_u64;
    let mut upto = |n: u64| {
        random = random.wrapping_mul(6_364_136_223_846_793_005) + 1;
        (random >> 33) % n
    };
    let (mut passes, mut at) = (Vec::new(), 1_000_000);
    let mut before: Vec<(Activity, u64)> = Vec::new();
    for _ in 0..45 {
        let read = at;
        at = match upto(8) {
            0 => at - upto(200),
            _ => at + 1 + upto(100),
        };
        let activity = [Working, Working, Waiting, Idle, Unknown][upto(5) as usize];
        let recorded = (upto(3) > 0).then(|| at - upto(400));
        passes.push((at, upto(6) == 0, activity, recorded));
        let now = timeline_of(&passes);
        assert!(now.is_sorted_by(|a, b| a.1 < b.1), "{now:?}");
        let last = now.last().unwrap();
        assert!(last.0 == activity && last.1 <= at, "{now:?} at {at}");
        // Also a state that began at the last pass itself.
        let point = before.last().is_some_and(|s| s.1 == read);
        let kept = (read + u64::from(point)).min(at);
        let known: Vec<_> = before.iter().filter(|s| s.1 < kept).skip(1).collect();
        let still: Vec<_> = now.iter().filter(|s| s.1 < kept).skip(1).collect();
        assert_eq!(still, known, "read at {read}, then {:?}", passes.last());
        before = now;
    }
}

/// A stopped turn that goes on keeps the date it began at.
#[test]
fn a_stop_within_a_turn_stays_in_its_timeline() {
    use Activity::{Suspended, Unknown, Working};
    let turn = Some(1_000);
    let mut passes = vec![
        (10_000, false, Working, turn),
        (20_000, false, Suspended, None),
        (50_000, false, Suspended, None),
        (60_000, false, Working, turn),
        (80_000, false, Working, turn),
    ];
    let stop = [(Working, 1_000), (Suspended, 20_000)];
    assert_eq!(timeline_of(&passes)[..2], stop);
    assert_eq!(timeline_of(&passes)[2..], [(Working, 60_000)]);
    // Stopped again, and continued while the machine slept.
    passes.push((90_000, false, Suspended, None));
    passes.push((95_000, false, Suspended, None));
    passes.push((900_000, true, Working, turn));
    passes.push((910_000, false, Working, turn));
    assert_eq!(
        timeline_of(&passes)[3..],
        [(Suspended, 90_000), (Unknown, 95_000), (Working, 900_000)]
    );
}

#[test]
fn time_in_which_no_pass_read_a_row_is_unknown_in_its_timeline() {
    use Activity::{Idle, Unknown, Working};
    let after = |activity, recorded| {
        let passes = [
            (100, false, Working, None),
            (5_000, false, Working, None),
            (900_000, true, activity, recorded),
            (903_000, false, activity, recorded),
        ];
        timeline_of(&passes)[1..].to_vec()
    };
    let unknown = [(Unknown, 5_000), (Working, 900_000)];
    assert_eq!(after(Working, None), unknown);
    assert_eq!(after(Working, Some(90)), unknown, "a turn's old date");
    assert_eq!(
        after(Idle, Some(600_000)),
        [(Unknown, 5_000), (Idle, 600_000)]
    );
}

#[test]
fn a_state_seen_once_before_a_gap_stays_in_the_timeline() {
    use Activity::{Failed, Suspended, Unknown, Waiting, Working};
    for seen in [Waiting, Failed, Suspended] {
        for (gap, next) in [(true, 80_200), (false, 80_200), (true, 202)] {
            let passes = [
                (100, false, Working, Some(50)),
                (200, false, seen, None),
                (next, gap, Working, None),
            ];
            let known = [(Working, 50), (seen, 200), (Unknown, 201), (Working, next)];
            assert_eq!(timeline_of(&passes), known);
        }
    }
}

/// A pass that cannot read a row's home holds the row, for at most a
/// minute.
#[test]
fn a_minute_in_which_a_home_could_not_be_read_is_unknown() {
    use Activity::{Unknown, Working};
    let held_until = |back: u64| {
        let mut history = History::default();
        let mut rows = crate::demo::snapshot().agents;
        rows.truncate(1);
        (rows[0].activity, rows[0].activity_since_ms) = (Working, None);
        let (mut held, paused) = (Held::default(), Paused::default());
        history.observe(&rows, 1_000, false, &held, &paused);
        held.homes.insert(rows[0].home_id.clone());
        for at_ms in (2_000..back).step_by(1_000) {
            history.observe(&[], at_ms, false, &held, &paused);
        }
        history.observe(&rows, back, false, &Held::default(), &paused);
        history.date(&mut rows);
        let stretches = rows[0].timeline.iter();
        stretches
            .map(|s| (s.activity, s.since_ms))
            .collect::<Vec<_>>()
    };
    assert_eq!(held_until(61_000), [(Working, 1_000)]);
    assert_eq!(
        held_until(62_000),
        [(Working, 1_000), (Unknown, 1_001), (Working, 62_000)]
    );
}

/// The slowest pace starts a pass each minute, and a pass takes a moment.
#[test]
fn a_pass_each_minute_leaves_no_time_unread() {
    use Activity::Working;
    let passes = [0, 60_200, 120_100, 180_900].map(|at| (at + 100, false, Working, None));
    assert_eq!(timeline_of(&passes), [(Working, 100)]);
}

#[test]
fn a_timeline_is_an_hour_and_bounded() {
    use Activity::{Idle, Working};
    const HOUR: u64 = 3_600_000;
    let each = |step: u64| {
        let passes: Vec<_> = (0..=2 * HOUR / step)
            .map(|i| {
                (
                    i * step,
                    false,
                    if i % 2 == 0 { Working } else { Idle },
                    None,
                )
            })
            .collect();
        timeline_of(&passes)
    };
    let slow = each(50_000);
    assert_eq!(slow.len(), 73);
    assert!(slow[0].1 <= HOUR && slow[1].1 > HOUR, "{slow:?}");
    let fast = each(10_000);
    assert_eq!(fast.len(), STRETCHES_MAX);
    assert_eq!(fast.last(), Some(&(Working, 2 * HOUR)));
}

/// A row that appears is dated only when it is new, and one of a home
/// that could not be read only when that was short.
#[test]
fn a_state_that_may_have_begun_unseen_has_no_time() {
    const NOW: u64 = 10_000_000;
    let since = |started: Option<u64>| {
        let mut history = History::default();
        let none = (Held::default(), Paused::default());
        history.observe(&[], NOW - 1_000, false, &none.0, &none.1);
        let mut rows = crate::demo::snapshot().agents;
        rows.truncate(1);
        rows[0].activity_since_ms = None;
        rows[0].started_at_ms = started;
        history.observe(&rows, NOW, false, &none.0, &none.1);
        history.date(&mut rows);
        rows[0].activity_since_ms
    };
    assert_eq!(since(Some(NOW - 2_000)), Some(NOW));
    assert_eq!(since(Some(NOW - 3_600_000)), None);
    assert_eq!(since(Some(NOW + 500_000)), None, "by another clock");
    assert_eq!(since(None), None);

    let held_for = |ms: u64| {
        let mut history = History::default();
        let mut rows = crate::demo::snapshot().agents;
        rows.truncate(1);
        rows[0].activity_since_ms = None;
        rows[0].activity = Activity::Idle;
        let (mut held, paused) = (Held::default(), Paused::default());
        history.observe(&rows, NOW, false, &held, &paused);
        held.homes.insert(rows[0].home_id.clone());
        for at_ms in (NOW..NOW + ms).step_by(10_000) {
            history.observe(&[], at_ms, false, &held, &paused);
        }
        rows[0].activity = Activity::Working;
        history.observe(&rows, NOW + ms, false, &Held::default(), &paused);
        history.date(&mut rows);
        rows[0].activity_since_ms
    };
    assert_eq!(held_for(20_000), Some(NOW + 20_000));
    assert_eq!(held_for(3_600_000), None);
}

/// A row's id, its parent and its output count.
type Wrote = (&'static str, Option<&'static str>, Option<u64>);

/// What the last of `passes`, each with its minute, says of the row `id`:
/// the tokens of the hour, and the minute they are counted from.
fn wrote(passes: &[(u64, Vec<Wrote>)], held: &Held, id: &str) -> (Option<u64>, Option<u64>) {
    use crate::kill::test_support::{NOW, row};
    let mut history = History::default();
    let mut records: HashMap<&str, Records> = HashMap::new();
    let mut rows = Vec::new();
    for (minute, pass) in passes {
        let at_ms = NOW + minute * 60_000;
        let mut written = HashMap::new();
        rows = pass
            .iter()
            .map(|&(id, parent, output)| {
                let mut row = row(id, id, 30, parent, RowKind::Session);
                let records = records.entry(id).or_default();
                let new = records.count(&mut row.usage, output, at_ms);
                written.extend(new.map(|new| (id.to_owned(), new)));
                row
            })
            .collect();
        history.observe(&rows, at_ms, false, held, &Paused::default());
        history.read_output(&written, at_ms);
        history.date(&mut rows);
    }
    let usage = &rows.iter().find(|row| row.id == id).unwrap().usage;
    let since = usage.output_counted_since_ms.map(|at| (at - NOW) / 60_000);
    (usage.output_last_hour, since)
}

/// What a row wrote before the first pass is unknown, and the rest leaves
/// the hour as it ages.
#[test]
fn a_row_tells_what_it_wrote_in_the_last_hour() {
    let pass = |minute, output| (minute, vec![("a", None, output)]);
    for (passes, expected) in [
        (vec![pass(0, None)], (None, None)),
        // One pass tells nothing of what is new.
        (vec![pass(0, Some(900))], (None, None)),
        (vec![pass(0, None), pass(9, Some(900))], (None, None)),
        (
            vec![pass(0, None), pass(9, Some(900)), pass(10, Some(900))],
            (Some(0), Some(9)),
        ),
        (
            vec![pass(0, Some(900)), pass(5, Some(999))],
            (Some(99), Some(0)),
        ),
        (
            vec![pass(0, Some(900)), pass(5, Some(999)), pass(8, None)],
            (Some(99), Some(0)),
        ),
        (
            vec![
                pass(0, Some(900)),
                pass(5, Some(999)),
                pass(30, Some(1_019)),
                pass(60, Some(1_022)),
            ],
            (Some(122), Some(0)),
        ),
        (
            vec![
                pass(0, Some(900)),
                pass(5, Some(999)),
                pass(30, Some(1_019)),
                pass(70, Some(1_022)),
            ],
            (Some(23), Some(0)),
        ),
        (
            vec![pass(0, Some(500)), pass(120, Some(500))],
            (Some(0), Some(0)),
        ),
    ] {
        assert_eq!(
            wrote(&passes, &Held::default(), "a"),
            expected,
            "{passes:?}"
        );
    }
}

/// Each row has the rows below it, and keeps what they wrote once they
/// ended, whichever ends first.
#[test]
fn a_row_tells_what_its_subagents_wrote() {
    let a = |output| ("a", None, Some(output));
    let b = |output| ("b", Some("a"), Some(output));
    let c = |output| ("c", Some("b"), Some(output));
    let after = |passes: &[(u64, Vec<Wrote>)], held: &Held, id| {
        let all = [(0, vec![a(0), b(0), c(0)]), (1, vec![a(1), b(20), c(300)])];
        wrote(&[&all, passes].concat(), held, id)
    };
    let none = Held::default();
    for (id, tokens) in [("a", 321), ("b", 320), ("c", 300)] {
        assert_eq!(after(&[], &none, id), (Some(tokens), Some(0)), "{id}");
    }
    for ends in [
        vec![(2, vec![a(1)])],
        vec![(2, vec![a(1), b(20)]), (3, vec![a(1)])],
    ] {
        assert_eq!(after(&ends, &none, "a"), (Some(321), Some(0)), "{ends:?}");
    }
    // A row whose own count no pass has read yet has theirs, and goes on
    // from there.
    let unread = |b| vec![("a", None, None), ("b", Some("a"), Some(b))];
    let alone = |output| vec![("a", None, output)];
    for (passes, expected) in [
        (vec![], (None, None)),
        (vec![(1, unread(570))], (Some(70), Some(0))),
        (
            vec![(1, unread(570)), (2, alone(None))],
            (Some(70), Some(0)),
        ),
        (
            vec![
                (1, unread(570)),
                (2, alone(None)),
                (3, alone(Some(900))),
                (4, alone(Some(905))),
            ],
            (Some(75), Some(0)),
        ),
    ] {
        let passes = [vec![(0, unread(500))], passes].concat();
        assert_eq!(wrote(&passes, &none, "a"), expected, "{passes:?}");
    }
    // One that comes back counts anew, so nothing counts twice.
    let back = [
        (2, vec![a(1)]),
        (3, vec![a(1), b(25)]),
        (4, vec![a(1), b(29)]),
    ];
    assert_eq!(after(&back, &none, "a"), (Some(325), Some(0)));
    assert_eq!(after(&back, &none, "b"), (Some(4), Some(3)));
    // One that a pass could not tell of has not ended.
    let held = Held {
        homes: HashSet::from(["claude-home".into()]),
        ..Held::default()
    };
    let missing = [(2, vec![a(1), b(20)])];
    assert_eq!(after(&missing, &held, "b"), (Some(320), Some(0)));
}

/// Where the records of one row do not say when it wrote something that
/// is partly in the hour, the hour of every row begins after that, and
/// after what another row wrote at a time not known that overlaps it. A
/// session that ended has its part in it.
#[test]
fn the_hour_of_all_rows_begins_after_a_time_that_nobody_can_place() {
    use crate::kill::test_support::{NOW, row};
    let at = |minute: u64| NOW + minute * 60_000;
    let mut history = History::default();
    let mut told = Vec::new();
    let mut written: HashMap<_, Written> = HashMap::new();
    let a = written.entry("a".into()).or_default();
    a.add(Some(at(5)), 7);
    a.add(Some(at(44)), 2);
    a.add_between(at(30), at(48), 3);
    a.add(Some(at(49)), 4);
    let b = written.entry("b".into()).or_default();
    b.add_between(at(0), at(40), 50);
    let first = HashMap::from(["a", "b"].map(|id| (id.to_owned(), Written::default())));
    for (minute, written, open) in [
        (0, &first, 2),
        (50, &written, 2),
        (70, &first, 2),
        (71, &first, 1),
    ] {
        let mut rows =
            ["a", "b"].map(|id| row(id, id, 30, None, RowKind::Session))[..open].to_vec();
        let (held, idle) = (Held::default(), Paused::default());
        history.observe(&rows, at(minute), false, &held, &idle);
        history.read_output(written, at(minute));
        history.date(&mut rows);
        let hour = |row: &Agent| {
            (
                row.usage.output_last_hour,
                row.usage.output_counted_since_ms,
            )
        };
        told.push(rows.iter().map(hour).collect::<Vec<_>>());
    }
    let hour = |tokens, minute| (Some(tokens), Some(at(minute)));
    assert_eq!(told[1], [hour(16, 0), hour(50, 0)]);
    assert_eq!(told[2], [hour(4, 48), hour(0, 48)]);
    assert_eq!(told[3], [hour(4, 48)]);
    let (id, b) = &history.ended[0];
    let b = b.told(id, history.hour_from_ms);
    assert_eq!((b.output_last_hour, b.output_counted_since_ms), hour(0, 48));
}

/// A session is in the rows or has ended, with its whole hour, and in
/// neither while no pass can tell. What it did is known until a pass last
/// read it, also where that pass is long ago.
#[test]
fn a_session_that_ended_keeps_its_hour() {
    use crate::kill::test_support::{NOW, row};
    use Activity::{Idle, Unknown, Working};
    let at = |minute: u64| NOW + minute * 60_000;
    let session = |id, parent, activity, since| {
        let mut agent = row(id, id, 30, parent, RowKind::Session);
        agent.home_id = "home".into();
        (agent.activity, agent.activity_since_ms) = (activity, Some(at(since)));
        agent.started_at_ms = Some(at(0));
        agent
    };
    let rows = |minute| {
        // It comes back with a state from before it was gone, in another
        // folder, and ends again.
        let a = match minute {
            0..=20 => Some(session("a", None, Working, 0)),
            30..=35 => {
                let mut a = session("a", None, Idle, 18);
                a.project = Some("/moved".into());
                Some(a)
            }
            _ => None,
        };
        let b = (minute <= 10).then(|| session("b", Some("a"), Working, 0));
        let c = (minute <= 33).then(|| session("c", None, Idle, 0));
        [a, b, c].into_iter().flatten().collect()
    };
    // What it wrote is known where that is nothing, too.
    for writes in [1, 0] {
        let mut history = History::default();
        let mut told = HashMap::new();
        for minute in 0..=100 {
            let mut snapshot = Snapshot::empty();
            snapshot.captured_at_ms = at(minute);
            snapshot.agents = rows(minute);
            let wrote = |all: &[(u64, u64)]| {
                let mut written = Written::default();
                for &(_, tokens) in all.iter().filter(|(when, _)| *when == minute) {
                    written.add(Some(at(minute)), tokens * writes);
                }
                written
            };
            let written = HashMap::from([
                ("a".into(), wrote(&[(10, 5), (33, 70)])),
                ("b".into(), wrote(&[(10, 40)])),
            ]);
            // No pass can tell of `c` until one that comes after a gap.
            let mut held = Held::default();
            if (34..41).contains(&minute) {
                held.rows.insert("c".into());
            }
            let gap = minute == 41;
            history.record(&mut snapshot, &written, gap, held, &Paused::default());
            let ago = |ms: u64| (ms - NOW) / 60_000;
            let did = |timeline: Vec<Stretch>| {
                let did = timeline.iter().map(|s| (s.activity, ago(s.since_ms)));
                did.collect::<Vec<_>>()
            };
            let open = snapshot.agents.into_iter().find(|row| row.id == "a");
            let open = open.map(|a| (did(a.timeline), a.usage.output_last_hour));
            let ended = snapshot.ended_sessions.into_iter().map(|past| {
                let last = ago(past.last_seen_ms);
                (past.row_id, last, did(past.timeline), past.output_last_hour)
            });
            told.insert(minute, (open, ended.collect::<Vec<_>>()));
        }
        let first = vec![(Working, 0)];
        let whole = vec![(Working, 0), (Unknown, 20), (Idle, 30)];
        let a =
            |last, did: &Vec<_>, tokens| ("a".to_owned(), last, did.clone(), Some(tokens * writes));
        let c = || ("c".to_owned(), 33, vec![(Idle, 0)], None);
        for (minute, open, ended) in [
            (11, Some((first.clone(), Some(45 * writes))), vec![]),
            (21, None, vec![a(20, &first, 45)]),
            (30, Some((whole.clone(), Some(45 * writes))), vec![]),
            (35, Some((whole.clone(), Some(115 * writes))), vec![]),
            (36, None, vec![a(35, &whole, 115)]),
            (40, None, vec![a(35, &whole, 115)]),
            (41, None, vec![a(35, &whole, 115), c()]),
            (93, None, vec![a(35, &whole, 70), c()]),
            (94, None, vec![a(35, &whole, 0)]),
            (95, None, vec![a(35, &whole, 0)]),
            (96, None, vec![]),
        ] {
            assert_eq!(told[&minute], (open, ended), "{minute}, {writes}");
        }
    }
}

/// An account has what was written in its home, under the session that wrote
/// it or whose subagent did, also once they ended. Nothing of it can be of the
/// account that was signed in to the home before.
#[test]
fn an_account_tells_which_sessions_wrote_on_it() {
    use crate::kill::test_support::{NOW, row};
    let at = |minute: u64| NOW + minute * 60_000;
    let agent = |id, parent, home: &str| {
        let mut agent = row(id, id, 30, parent, RowKind::Session);
        agent.home_id = home.into();
        agent
    };
    let mut accounts = crate::demo::snapshot_at(NOW).account_usage;
    accounts.truncate(2);
    for (account, home) in accounts.iter_mut().zip(["one", "two"]) {
        (account.home_id, account.output) = (home.into(), None);
    }
    // When each of them was found signed in where another had been: `First`
    // where none had.
    use Before::*;
    #[derive(Clone, Copy, Debug)]
    enum Before {
        Unknown,
        First,
        At(u64),
    }
    type Told = Option<(u64, u64, &'static [(&'static str, u64)])>;
    let cases: [(u64, [Before; 2], [Told; 2]); 14] = [
        // One reading says nothing of what is new.
        (0, [First, First], [None, None]),
        (1, [First, First], [Some((0, 0, &[])), Some((0, 0, &[]))]),
        (
            10,
            [First, First],
            [
                Some((1, 0, &[("lead", 1)])),
                Some((320, 0, &[("past", 300), ("lead", 20)])),
            ],
        ),
        (
            10,
            [Unknown, First],
            [None, Some((320, 0, &[("past", 300), ("lead", 20)]))],
        ),
        // Its own session wrote nothing since, and only that one's subagent did.
        (
            10,
            [At(5), First],
            [
                Some((0, 6, &[])),
                Some((320, 0, &[("past", 300), ("lead", 20)])),
            ],
        ),
        // The minute of the change can have tokens of either.
        (
            10,
            [First, At(5)],
            [
                Some((1, 0, &[("lead", 1)])),
                Some((300, 6, &[("past", 300)])),
            ],
        ),
        (
            10,
            [First, At(7)],
            [Some((1, 0, &[("lead", 1)])), Some((0, 8, &[]))],
        ),
        (10, [At(10), At(9)], [None, Some((0, 10, &[]))]),
        // Its subagent ended in minute 11 and `past` in minute 21.
        (
            22,
            [First, First],
            [
                Some((1, 0, &[("lead", 1)])),
                Some((320, 0, &[("past", 300), ("lead", 20)])),
            ],
        ),
        (
            22,
            [First, At(5)],
            [
                Some((1, 0, &[("lead", 1)])),
                Some((300, 6, &[("past", 300)])),
            ],
        ),
        (
            22,
            [First, At(7)],
            [Some((1, 0, &[("lead", 1)])), Some((0, 8, &[]))],
        ),
        // Nobody knows when `new` wrote what the pass in minute 40 found.
        (
            41,
            [First, First],
            [
                Some((1, 0, &[("lead", 1)])),
                Some((4_320, 0, &[("new", 4_000), ("past", 300), ("lead", 20)])),
            ],
        ),
        (
            41,
            [First, At(35)],
            [Some((1, 0, &[("lead", 1)])), Some((0, 40, &[]))],
        ),
        // It is only partly in the hour.
        (99, [First, First], [Some((0, 40, &[])), Some((0, 40, &[]))]),
    ];
    let mut history = History::default();
    for minute in 0..100 {
        let mut snapshot = Snapshot::empty();
        snapshot.captured_at_ms = at(minute);
        snapshot.agents = vec![agent("lead", None, "one")];
        if minute <= 10 {
            let nested = agent("nested", Some("lead"), "two");
            snapshot.agents.push(nested);
        }
        if minute <= 20 {
            snapshot.agents.push(agent("past", None, "two"));
        }
        if minute >= 25 {
            snapshot.agents.push(agent("new", None, "two"));
        }
        let wrote = [(5, "lead", 1), (5, "nested", 20), (7, "past", 300)];
        let mut written: HashMap<String, Written> = HashMap::new();
        for agent in &snapshot.agents {
            let wrote = wrote
                .iter()
                .filter(|(when, id, _)| (minute, &*agent.id) == (*when, id));
            let new = written.entry(agent.id.clone()).or_default();
            wrote.for_each(|(_, _, tokens)| new.add(Some(at(minute)), *tokens));
        }
        match minute {
            31..40 => written.remove("new"),
            40 => {
                written.get_mut("new").unwrap().add(None, 4_000);
                None
            }
            _ => None,
        };
        history.record(
            &mut snapshot,
            &written,
            false,
            Held::default(),
            &Paused::default(),
        );
        for (_, signed_in, expected) in cases.iter().filter(|(when, ..)| *when == minute) {
            let mut accounts = accounts.clone();
            let since = |_, home: &str| match signed_in[usize::from(home == "two")] {
                Unknown => None,
                First => Some(0),
                At(minute) => Some(at(minute) + 30_000),
            };
            history.attribute(&mut accounts, &snapshot.agents, at(minute) + 30_000, since);
            let told = accounts.iter().map(|account| {
                account.output.as_ref().map(|output| {
                    let sessions = output.sessions.iter();
                    let sessions = sessions.map(|one| (one.row_id.as_str(), one.output_last_hour));
                    let since = (output.output_counted_since_ms - NOW) / 60_000;
                    (output.output_last_hour, since, sessions.collect::<Vec<_>>())
                })
            });
            let expected =
                expected.map(|told| told.map(|(all, since, by)| (all, since, by.to_vec())));
            assert_eq!(
                told.collect::<Vec<_>>(),
                expected,
                "{minute}, {signed_in:?}"
            );
        }
    }
}

/// One reading of a session says nothing of what is new in its home, also
/// where a session of another home has been read twice.
#[test]
fn an_account_waits_for_the_second_reading_of_a_session_of_its_home() {
    use crate::kill::test_support::{NOW, row};
    let mut history = History::default();
    for (minute, homes, counted) in [
        (0, &["one"][..], [false, false]),
        (1, &["one", "two"], [true, false]),
        (2, &["one", "two"], [true, true]),
    ] {
        let mut snapshot = crate::demo::snapshot_at(NOW + minute * 60_000);
        let rows = homes.iter().map(|&home| {
            let mut row = row(home, home, 30, None, RowKind::Session);
            row.home_id = home.into();
            row
        });
        snapshot.agents = rows.collect();
        snapshot.account_usage.truncate(2);
        for (account, home) in snapshot.account_usage.iter_mut().zip(["one", "two"]) {
            (account.home_id, account.output) = (home.into(), None);
        }
        let written = homes.iter().map(|&home| (home.into(), Written::default()));
        history.record(
            &mut snapshot,
            &written.collect(),
            false,
            Held::default(),
            &Paused::default(),
        );
        let (accounts, agents) = (&mut snapshot.account_usage, &snapshot.agents);
        history.attribute(accounts, agents, snapshot.captured_at_ms, |_, _| Some(0));
        let told = accounts.iter().map(|account| account.output.is_some());
        assert_eq!(told.collect::<Vec<_>>(), counted, "{minute}");
    }
}

/// The pass in which the session ends cannot tell of its subagent. What
/// that wrote is told once: by the session if it comes back before the
/// subagent ends, and else by the subagent itself.
#[test]
fn a_subagent_that_ends_after_its_session_tells_what_it_wrote() {
    use crate::kill::test_support::{NOW, row};
    let session = || row("a", "a", 30, None, RowKind::Session);
    let subagent = || row("b", "b", 30, Some("a"), RowKind::Subagent);
    let written = |tokens| {
        let mut written = Written::default();
        written.add(Some(NOW + 60_000), tokens);
        written
    };
    let both = HashMap::from([("a".into(), written(5)), ("b".into(), written(40))]);
    let own = |id: &str, tokens| (id.to_owned(), Some(tokens));
    for (back, open, ended) in [
        (false, vec![], vec![own("a", 5), own("b", 40)]),
        (true, vec![own("a", 45)], vec![]),
    ] {
        let mut history = History::default();
        let mut told = Vec::new();
        for (minute, agents, holds) in [
            (0, vec![session(), subagent()], false),
            (1, vec![session(), subagent()], false),
            (2, vec![], true),
            (3, back.then(session).into_iter().collect(), true),
            (4, back.then(session).into_iter().collect(), false),
        ] {
            let mut snapshot = Snapshot::empty();
            snapshot.captured_at_ms = NOW + minute * 60_000;
            snapshot.agents = agents;
            let held = Held {
                rows: holds.then(|| "b".to_owned()).into_iter().collect(),
                ..Held::default()
            };
            let written = match minute {
                0 => &HashMap::from([("a".into(), written(0)), ("b".into(), written(0))]),
                1 => &both,
                _ => &HashMap::new(),
            };
            history.record(&mut snapshot, written, false, held, &Paused::default());
            let rows = snapshot.agents.into_iter();
            let rows = rows.map(|row| (row.id, row.usage.output_last_hour));
            let past = snapshot.ended_sessions.into_iter();
            let mut past: Vec<_> = past.map(|p| (p.row_id, p.output_last_hour)).collect();
            past.sort();
            told.push((rows.collect::<Vec<_>>(), past));
        }
        assert_eq!(told[2], (vec![], vec![own("a", 5)]), "{back}");
        assert_eq!(told[4], (open, ended), "{back}");
    }
}

/// The latest are those that a pass read last, whenever it is known that
/// they ended.
#[test]
fn the_latest_hundred_sessions_that_ended_are_told() {
    use crate::kill::test_support::{NOW, row};
    let first = || "0".to_owned();
    let mut history = History::default();
    for (pass, open, holds, ended) in [
        (0, 0..101, false, 0),
        (1, 1..101, true, 0),
        (2, 0..0, true, 100),
        (3, 0..0, false, 100),
    ] {
        let mut snapshot = Snapshot::empty();
        snapshot.captured_at_ms = NOW + pass * 1_000;
        let session = |id: u32| {
            let id = id.to_string();
            row(&id, &id, 30, None, RowKind::Session)
        };
        snapshot.agents = open.map(session).collect();
        let held = Held {
            rows: holds.then(first).into_iter().collect(),
            ..Held::default()
        };
        history.record(
            &mut snapshot,
            &HashMap::new(),
            false,
            held,
            &Paused::default(),
        );
        let told = snapshot.ended_sessions.into_iter().map(|past| past.row_id);
        let told: HashSet<_> = told.collect();
        assert_eq!(
            (told.len(), told.contains("0")),
            (ended, false),
            "pass {pass}"
        );
    }
}

#[test]
fn events_name_the_row_they_concern() {
    let mut history = History::default();
    let agents = crate::demo::snapshot().agents;
    history.observe(&agents[..1], 1, false, &Held::default(), &Paused::default());
    history.observe(
        &agents[1..2],
        2,
        false,
        &Held::default(),
        &Paused::default(),
    );
    let events = history.events();
    assert_eq!(events.len(), 2);
    let ids: HashSet<_> = events.iter().map(|e| e.row_id.as_str()).collect();
    assert_eq!(
        ids,
        HashSet::from([agents[0].id.as_str(), agents[1].id.as_str()])
    );
}

/// The T3 Code process of the T3 Code tests.
const T3_HOST: ProcessKey = ProcessKey {
    pid: 10,
    started: 1,
};

/// A row that T3 Code hosts, `id` on the process `pid`.
fn t3_row(id: &str, session: &str, pid: u32, kind: RowKind) -> Agent {
    Agent {
        surface: Some(crate::providers::t3_code::SURFACE.into()),
        ..crate::kill::test_support::row(id, session, pid, None, kind)
    }
}

/// A row calls you when it did not before or has a question or an error that
/// the provider dates later, and only once a pass has seen what there is.
#[test]
fn a_row_calls_once_for_each_question_and_error() {
    use Activity::{Failed, Idle, Suspended, Unknown, Waiting, Working};
    let mut sessions = crate::demo::snapshot().agents;
    // The first session, resumed in another process.
    sessions[7] = Agent {
        id: "resumed".into(),
        ..sessions[0].clone()
    };
    // One with its ID in another home.
    sessions[8] = sessions[0].clone();
    sessions[8].id = "in another home".into();
    sessions[8].home_id = "another home".into();
    sessions[8].conversation.home_id = "another home".into();
    let mut history = History::default();
    let mut begun = 0;
    for (at_ms, rows, expected, why) in [
        (1, vec![(0, Waiting, None)], 0, "the first pass"),
        (2, vec![(0, Waiting, Some(1))], 0, "its date, read late"),
        (3, vec![(0, Suspended, None)], 0, "stopped"),
        (4, vec![(0, Unknown, None)], 0, "not known"),
        (5, vec![(0, Waiting, Some(1))], 0, "the same question"),
        (6, vec![(0, Waiting, None)], 0, "no date"),
        (7, vec![(0, Waiting, Some(99))], 0, "a date to come"),
        (8, vec![(0, Waiting, Some(1))], 0, "the same question again"),
        (
            9,
            vec![(0, Waiting, Some(8))],
            1,
            "another between two passes",
        ),
        (11, vec![(0, Suspended, None)], 0, "stopped again"),
        (
            13,
            vec![(0, Waiting, Some(12))],
            1,
            "another after the stop",
        ),
        (14, vec![(0, Working, None)], 0, "answered"),
        (15, vec![(0, Waiting, None), (1, Waiting, None)], 2, "two"),
        (16, vec![(1, Idle, None)], 0, "one ended, one answered"),
        (17, vec![(0, Waiting, None)], 0, "back with it"),
        (18, vec![(0, Working, None)], 0, "answered again"),
        (20, vec![(0, Failed, Some(19))], 1, "an error"),
        (22, vec![(0, Waiting, Some(21))], 1, "a dialog after it"),
        (23, vec![(0, Failed, Some(19))], 0, "the same error"),
        (24, vec![(0, Suspended, None)], 0, "stopped with it"),
        (25, vec![(0, Failed, Some(19))], 0, "the same error again"),
        (27, vec![(0, Failed, Some(26))], 1, "the next turn's error"),
        (29, vec![(0, Waiting, Some(28))], 1, "a question"),
        (31, vec![(0, Failed, Some(30))], 1, "an error after it"),
        (32, vec![(1, Idle, None)], 0, "ended"),
        (
            33,
            vec![(0, Failed, Some(30))],
            0,
            "back with the same error",
        ),
        (34, vec![(0, Failed, Some(19))], 0, "an older error again"),
        (35, vec![(2, Failed, Some(33))], 0, "a subagent that failed"),
        (36, vec![(2, Waiting, None)], 1, "a subagent that asks"),
        (37, vec![(5, Failed, Some(36))], 0, "one without its parent"),
        (38, vec![(5, Waiting, Some(37))], 1, "one that asks"),
        (39, vec![(6, Failed, Some(38))], 1, "a new one that failed"),
        (
            40,
            vec![(1, Idle, None), (0, Failed, Some(39))],
            1,
            "back with another",
        ),
        (41, vec![(7, Failed, Some(39))], 0, "resumed with it"),
        (43, vec![(7, Failed, Some(42))], 1, "its next error there"),
        (44, vec![(1, Idle, None)], 0, "ended there"),
        (45, vec![(0, Idle, None)], 0, "resumed, not read to its end"),
        (
            46,
            vec![(0, Failed, Some(42))],
            0,
            "resumed with that error",
        ),
        (47, vec![(6, Failed, Some(42))], 1, "another session's"),
        (48, vec![(8, Failed, Some(42))], 1, "another home's"),
        (
            90_000,
            vec![(3, Failed, Some(2))],
            0,
            "resumed with its error",
        ),
        (90_002, vec![(3, Failed, Some(90_001))], 1, "its next error"),
        (90_003, vec![(4, Idle, None)], 0, "not read to its end"),
        (90_004, vec![(4, Failed, Some(2))], 0, "an error read late"),
        (90_005, vec![(4, Idle, None)], 0, "answered"),
        (90_006, vec![(4, Waiting, Some(2))], 1, "an old question"),
        (
            90_007,
            vec![(4, Failed, None)],
            1,
            "an error without a date",
        ),
        (90_008, vec![(4, Failed, None)], 0, "the same one"),
        (90_009, vec![(1, Idle, None)], 0, "ended with it"),
        (90_010, vec![(4, Failed, None)], 0, "back with it"),
    ] {
        let mut snapshot = Snapshot::empty();
        snapshot.captured_at_ms = at_ms;
        for (index, activity, since_ms) in rows {
            let mut agent = sessions[index].clone();
            (agent.activity, agent.activity_since_ms) = (activity, since_ms);
            agent.parent_id = (index == 2).then(|| "parent".into());
            if index == 5 {
                snapshot.unobserved_parents.insert(agent.id.clone());
            }
            snapshot.agents.push(agent);
        }
        history.record(
            &mut snapshot,
            &HashMap::new(),
            false,
            Held::default(),
            &Paused::default(),
        );
        begun += expected;
        assert_eq!(snapshot.calls, begun, "{at_ms}: {why}");
    }
    let mut rows = sessions[..1].to_vec();
    rows[0].activity = Activity::Waiting;
    let held = Held {
        rows: HashSet::from([rows[0].id.clone()]),
        ..Held::default()
    };
    history.observe(&rows, 90_011, false, &Held::default(), &Paused::default());
    begun += 1;
    history.observe(&[], 90_012, false, &held, &Paused::default());
    history.observe(&rows, 90_013, false, &Held::default(), &Paused::default());
    assert_eq!(history.calls, begun, "one that a pass could not read");
}

/// What T3 Code's state says of the thread `lead-session` while its
/// T3 Code process runs.
fn lead_thread(waits: bool, resumes: bool) -> Paused {
    let thread = (Provider::Claude, String::from("lead-session"));
    let waiting = Waiting {
        thread: thread.clone(),
        host: T3_HOST,
        delegates: HashMap::from([((Provider::Claude, "delegate-session".into()), T3_HOST)]),
    };
    Paused {
        waiting: waits.then_some(waiting).into_iter().collect(),
        resuming: resumes.then_some(thread).into_iter().collect(),
        hosts: HashSet::from([T3_HOST]),
        fresh: true,
        ..Paused::default()
    }
}

fn lifecycle(history: &History) -> Vec<(EventKind, String, u64)> {
    let events = history.events().into_iter();
    events.map(|e| (e.kind, e.row_id, e.at_ms)).collect()
}

/// A T3 Code thread whose process T3 Code ends while it waits for its
/// delegates neither ends nor starts again when its next turn starts
/// another process; once it no longer waits without a row, it ends.
#[test]
fn a_waiting_t3_code_thread_neither_ends_nor_starts_again() {
    let lead = t3_row("lead", "lead-session", 30, RowKind::Session);
    let delegate = t3_row("delegate", "delegate-session", 20, RowKind::Session);
    let (waiting, resuming) = (lead_thread(true, false), lead_thread(false, true));
    let idle = lead_thread(false, false);
    let none = Held::default();
    let alone = std::slice::from_ref(&delegate);
    let mut history = History::default();
    history.observe(&[lead.clone(), delegate.clone()], 1, false, &none, &idle);
    history.observe(alone, 2, false, &none, &waiting);
    history.observe(alone, 3, false, &none, &waiting);
    history.observe(alone, 4, false, &none, &resuming);
    let resumed = t3_row("lead again", "lead-session", 31, RowKind::Session);
    history.observe(&[resumed.clone(), delegate.clone()], 5, false, &none, &idle);
    assert_eq!(lifecycle(&history), []);
    history.observe(alone, 6, false, &none, &idle);
    assert_eq!(lifecycle(&history), [(EventKind::Ended, resumed.id, 6)]);

    // A thread that stops waiting without a row of its own ends once
    // the handoff to its next turn is over.
    let mut history = History::default();
    history.observe(&[lead.clone(), delegate.clone()], 1, false, &none, &idle);
    history.observe(alone, 2, false, &none, &waiting);
    let over = 2 + GRACE.as_millis() as u64;
    history.observe(alone, over - 1, false, &none, &idle);
    assert_eq!(lifecycle(&history), []);
    history.observe(alone, over, false, &none, &idle);
    assert_eq!(lifecycle(&history), [(EventKind::Ended, lead.id, over)]);
}

/// The lead's conversation opened in a terminal is a row of its own: it
/// gives the thread no hour and takes none from it.
#[test]
fn a_terminal_on_a_t3_code_thread_keeps_its_hour_to_itself() {
    use Activity::{Idle, Unknown, Working};
    let row = |id, pid, activity, since| Agent {
        activity,
        activity_since_ms: Some(since),
        started_at_ms: None,
        ..t3_row(id, "lead-session", pid, RowKind::Session)
    };
    let terminal = |since| Agent {
        surface: Some("cli".into()),
        ..row("terminal", 40, Idle, since)
    };
    let delegate = t3_row("delegate", "delegate-session", 20, RowKind::Session);
    let (waiting, idle) = (lead_thread(true, false), lead_thread(false, false));
    let none = Held::default();
    let hour = |history: &History, agent: Agent| {
        let mut rows = [agent];
        history.date(&mut rows);
        let [row] = rows;
        row.timeline
            .iter()
            .map(|s| (s.activity, s.since_ms))
            .collect::<Vec<_>>()
    };

    // It closes while the thread waits, with and without a lead before.
    for lead in [None, Some(row("lead", 30, Working, 500))] {
        let mut history = History::default();
        let first: Vec<_> = lead.clone().into_iter().collect();
        let with = |rows: &[Agent]| [rows, std::slice::from_ref(&delegate)].concat();
        history.observe(&with(&first), 1_000, false, &none, &idle);
        for at in [1_500, 41_500, 81_500] {
            history.observe(&with(&[terminal(1_000)]), at, false, &none, &waiting);
        }
        history.observe(&with(&[]), 88_000, false, &none, &waiting);
        assert_eq!(
            lifecycle(&history)[0],
            (EventKind::Ended, "terminal".into(), 88_000)
        );
        let back = row("lead again", 31, Working, 111_100);
        let opened = terminal(111_500);
        let both = with(&[back.clone(), opened.clone()]);
        history.observe(&both, 112_000, false, &none, &idle);
        let own = match lead {
            None => vec![(Working, 111_100)],
            Some(_) => vec![(Working, 500), (Unknown, 1_000), (Working, 111_100)],
        };
        assert_eq!(hour(&history, back), own);
        let own = [(Idle, 1_000), (Unknown, 81_500), (Idle, 111_500)];
        assert_eq!(hour(&history, opened), own);
    }
}

/// The time without a process is in no state that TTAM read.
#[test]
fn a_t3_code_thread_that_waited_for_its_delegates_keeps_its_hour() {
    use Activity::{Unknown, Working};
    let working = |id, pid, recorded| Agent {
        activity: Working,
        activity_since_ms: recorded,
        started_at_ms: None,
        ..t3_row(id, "lead-session", pid, RowKind::Session)
    };
    let old = Some(500);
    // The date its turn had before is no date of its return, whenever a
    // pass reads it; a later one is.
    for (id, dates, back) in [
        ("lead again", [None, None], 61_000),
        ("lead", [None, old], 61_000),
        ("lead again", [old, old], 61_000),
        ("lead", [old, old], 61_000),
        ("lead", [Some(55_000), Some(55_000)], 55_000),
    ] {
        let lead = working("lead", 30, old);
        let delegate = t3_row("delegate", "delegate-session", 20, RowKind::Session);
        let (waiting, idle) = (lead_thread(true, false), lead_thread(false, false));
        let none = Held::default();
        let alone = std::slice::from_ref(&delegate);
        let mut history = History::default();
        for at in [1_000, 31_000] {
            history.observe(&[lead.clone(), delegate.clone()], at, false, &none, &idle);
        }
        history.observe(alone, 41_000, false, &none, &waiting);
        history.observe(alone, 51_000, false, &none, &lead_thread(false, true));
        let mut rows = vec![];
        for (at, date) in [61_000, 81_000].into_iter().zip(dates) {
            rows = vec![working(id, 31, date), delegate.clone()];
            history.observe(&rows, at, false, &none, &idle);
        }
        history.date(&mut rows);
        let stretches = rows[0].timeline.iter().map(|s| (s.activity, s.since_ms));
        let hour = [(Working, 500), (Unknown, 31_000), (Working, back)];
        assert_eq!(stretches.collect::<Vec<_>>(), hour, "{id} {dates:?}");
    }
}

/// Nothing was written while it had no process, so the hour of the rows
/// has no hole.
#[test]
fn a_t3_code_thread_that_comes_back_goes_on_with_what_it_wrote() {
    let mut records: HashMap<&str, Records> = HashMap::new();
    let mut history = History::default();
    for minute in 0..=70 {
        let at_ms = 60_000 * minute;
        let mut written = HashMap::new();
        let mut row = |id: &'static str, session, pid, output| {
            let mut row = t3_row(id, session, pid, RowKind::Session);
            let records = records.entry(id).or_default();
            let mut new = records.count(&mut row.usage, Some(output), at_ms).unwrap();
            if (id, minute) == ("lead again", 45) {
                // What a reader counted before it first told is not the row's.
                new.add(Some(at_ms), 500);
            }
            written.insert(id.to_owned(), new);
            row
        };
        let mut rows = vec![row("delegate", "delegate-session", 20, 7)];
        match minute {
            0..15 => rows.push(row("lead", "lead-session", 30, 100 * minute)),
            45.. => rows.push(row("lead again", "lead-session", 31, minute)),
            _ => {}
        }
        let thread = lead_thread((15..45).contains(&minute), false);
        history.observe(&rows, at_ms, false, &Held::default(), &thread);
        history.read_output(&written, at_ms);
        history.date(&mut rows);
        let lead = rows.iter().find(|row| row.id != "delegate");
        let lead = lead.map(|row| &row.usage);
        let usage = lead.map(|u| (u.output_last_hour, u.output_counted_since_ms));
        let wrote = match minute {
            1..15 => 100 * minute,
            0 | 15..45 => continue,
            45..=61 => 1_400 + minute - 45,
            // What it wrote in the first minutes leaves the hour.
            _ => 1_400 - 100 * (minute - 61) + minute - 45,
        };
        assert_eq!(usage, Some((Some(wrote), Some(0))), "{minute}");
    }
}

/// The parked conversation opened in a terminal is a row of its own that
/// starts, and the thread's return to T3 Code still starts nothing. The
/// answer that stands in for a failed read keeps a park but never renews
/// it.
#[test]
fn only_a_t3_code_row_and_a_fresh_answer_carry_a_parked_thread() {
    let lead = t3_row("lead", "lead-session", 30, RowKind::Session);
    let delegate = t3_row("delegate", "delegate-session", 20, RowKind::Session);
    let back = t3_row("lead again", "lead-session", 31, RowKind::Session);
    let terminal = Agent {
        surface: Some("cli".into()),
        ..crate::kill::test_support::row("terminal", "lead-session", 40, None, RowKind::Session)
    };
    let (waiting, idle) = (lead_thread(true, false), lead_thread(false, false));
    let none = Held::default();
    let alone = std::slice::from_ref(&delegate);
    let mut history = History::default();
    history.observe(&[lead.clone(), delegate.clone()], 1, false, &none, &idle);
    history.observe(alone, 2, false, &none, &waiting);
    let opened = [terminal.clone(), delegate.clone()];
    history.observe(&opened, 3, false, &none, &waiting);
    let started = (EventKind::Started, terminal.id.clone(), 3);
    assert_eq!(lifecycle(&history), std::slice::from_ref(&started));
    history.observe(
        &[terminal.clone(), back, delegate.clone()],
        4,
        false,
        &none,
        &idle,
    );
    assert_eq!(lifecycle(&history), [started]);

    // A terminal session in the same conversation cannot take
    // the place of a T3 Code lead when it closes.
    let mut history = History::default();
    history.observe(&opened, 1, false, &none, &idle);
    history.observe(alone, 2, false, &none, &waiting);
    assert_eq!(lifecycle(&history), [(EventKind::Ended, terminal.id, 2)]);

    let stale = Paused {
        fresh: false,
        ..lead_thread(true, false)
    };
    let mut history = History::default();
    history.observe(&[lead.clone(), delegate.clone()], 1, false, &none, &idle);
    history.observe(alone, 2, false, &none, &waiting);
    let over = 2 + GRACE.as_millis() as u64;
    history.observe(alone, over - 1, false, &none, &stale);
    history.observe(alone, over, false, &none, &idle);
    assert_eq!(lifecycle(&history), [(EventKind::Ended, lead.id, over)]);
}

/// Between a lead's last delegate and its next turn a pass may show no
/// row that T3 Code hosts: the parked lead stays while its T3 Code
/// process runs, and ends when that process exits. A pass that cannot
/// tell keeps it.
#[test]
fn a_parked_t3_code_thread_outlasts_a_handoff_while_its_t3_code_process_runs() {
    let lead = t3_row("lead", "lead-session", 30, RowKind::Session);
    let delegate = t3_row("delegate", "delegate-session", 20, RowKind::Session);
    let back = t3_row("lead again", "lead-session", 31, RowKind::Session);
    let idle = lead_thread(false, false);
    let none = Held::default();
    let parked = || {
        let mut history = History::default();
        history.observe(&[lead.clone(), delegate.clone()], 1, false, &none, &idle);
        let alone = std::slice::from_ref(&delegate);
        history.observe(alone, 2, false, &none, &lead_thread(true, false));
        history
    };
    let mut history = parked();
    history.observe(&[], 3, false, &none, &idle);
    history.observe(std::slice::from_ref(&back), 4, false, &none, &idle);
    let delegate_ended = (EventKind::Ended, delegate.id.clone(), 3);
    assert_eq!(lifecycle(&history), std::slice::from_ref(&delegate_ended));

    // T3 Code exits during the handoff.
    let mut history = parked();
    let exited = Paused {
        hosts: HashSet::new(),
        ..lead_thread(false, false)
    };
    history.observe(&[], 3, false, &none, &exited);
    let mut events = lifecycle(&history);
    events.sort_by(|a, b| a.1.cmp(&b.1));
    let mut expected = [delegate_ended, (EventKind::Ended, lead.id.clone(), 3)];
    expected.sort_by(|a, b| a.1.cmp(&b.1));
    assert_eq!(events, expected);

    // The lead's own home is also unreadable. It could have returned
    // elsewhere, even with no sign of the original host.
    let mut history = parked();
    let held = Held {
        homes: HashSet::from([delegate.home_id.clone()]),
        ..Held::default()
    };
    let unread = history.held_threads(&held);
    assert!(unread.contains(&(Provider::Claude, "delegate-session".into())));
    let unknown = Paused {
        unread,
        ..Paused::default()
    };
    let late = 3 * GRACE.as_millis() as u64;
    history.observe(&[], late, false, &held, &unknown);
    history.observe(&[back, delegate], late + 1, false, &none, &idle);
    assert_eq!(lifecycle(&history), []);
}

#[test]
fn a_gap_in_another_thread_cannot_extend_a_finished_handoff() {
    let lead = t3_row("lead", "lead-session", 30, RowKind::Session);
    let delegate = t3_row("delegate", "delegate-session", 20, RowKind::Session);
    let other = t3_row("other", "other-session", 40, RowKind::Session);
    let all = [lead, delegate, other];
    let mut history = History::default();
    let none = Held::default();
    history.observe(&all, 1, false, &none, &lead_thread(false, false));
    history.observe(&all[1..], 2, false, &none, &lead_thread(true, false));
    let held = Held {
        processes: HashSet::from([all[2].owner]),
        read: HashSet::from([all[2].home_id.clone()]),
        ..Held::default()
    };
    let idle = Paused {
        unread: history.held_threads(&held),
        ..lead_thread(false, false)
    };
    let end = 2 + GRACE.as_millis() as u64;
    history.observe(&all[1..2], end - 1, false, &held, &idle);
    assert_eq!(lifecycle(&history), []);
    history.observe(&all[1..2], end, false, &held, &idle);
    assert_eq!(
        lifecycle(&history),
        [(EventKind::Ended, all[0].id.clone(), end)]
    );
}

/// The subagent and workflow rows of a waiting thread share its
/// conversation but are not parked: they end and start as any row.
#[test]
fn the_children_of_a_waiting_t3_code_thread_keep_their_events() {
    let lead = t3_row("lead", "lead-session", 30, RowKind::Session);
    let child = t3_row("child", "lead-session", 30, RowKind::Subagent);
    let delegate = t3_row("delegate", "delegate-session", 20, RowKind::Session);
    let idle = lead_thread(false, false);
    let none = Held::default();
    let mut history = History::default();
    let all = [lead, child.clone(), delegate.clone()];
    history.observe(&all, 1, false, &none, &idle);
    let alone = std::slice::from_ref(&delegate);
    history.observe(alone, 2, false, &none, &lead_thread(true, false));
    assert_eq!(lifecycle(&history), [(EventKind::Ended, child.id, 2)]);
    let back = t3_row("lead again", "lead-session", 31, RowKind::Session);
    let member = t3_row("member", "lead-session", 31, RowKind::WorkflowAgent);
    let rows = [back, member.clone(), delegate];
    history.observe(&rows, 3, false, &none, &idle);
    assert_eq!(lifecycle(&history)[0], (EventKind::Started, member.id, 3));
    assert_eq!(lifecycle(&history).len(), 2);
}

/// One pass of the T3 Code part of a collection over `agents` and
/// `processes`: the helpers it shows.
fn t3_pass(
    t3_code: &mut T3Code,
    history: &mut History,
    home: &std::path::Path,
    agents: &[Agent],
    processes: &[ProcessInfo],
    held: &Held,
    at_ms: u64,
) -> Vec<String> {
    let paused = t3_code.paused(
        Some(home),
        agents,
        history.parks(),
        history.held_threads(held),
        processes,
        &mut Vec::new(),
    );
    let mut snapshot = Snapshot::empty();
    let owners = agents.iter().map(|a| a.owner).collect();
    hosts(
        &mut snapshot,
        processes,
        &[],
        &owners,
        &paused.waiting,
        &mut HashMap::new(),
        false,
    );
    history.observe(agents, at_ms, false, held, &paused);
    let helpers = snapshot.helpers.into_iter();
    helpers
        .map(|h| format!("{} · {}", h.label, h.detail.unwrap_or_default()))
        .collect()
}

/// One T3 Code process, with a Claude CLI process for each visible
/// row and optionally another whose registration cannot be placed.
struct Handoff {
    home: tempfile::TempDir,
    db: std::path::PathBuf,
    host: ProcessKey,
    unread_homes: HashSet<String>,
    state: T3Code,
    history: History,
}

impl Handoff {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join(".t3/userdata");
        std::fs::create_dir_all(&folder).unwrap();
        Self {
            db: crate::providers::t3_code::tests::database(&folder),
            home,
            host: T3_HOST,
            unread_homes: HashSet::new(),
            state: T3Code::default(),
            history: History::default(),
        }
    }

    fn update(&self, sql: &str) {
        crate::providers::database::fixture(&self.db)
            .execute_batch(sql)
            .unwrap();
    }

    fn pass(
        &mut self,
        visible: &[Agent],
        unread: Option<&Agent>,
        at_ms: u64,
    ) -> (Vec<String>, Vec<(EventKind, String, u64)>) {
        use crate::providers::t3_code::tests::process;
        let mut held = Held {
            homes: self.unread_homes.clone(),
            ..Held::default()
        };
        if let Some(row) = unread {
            held.processes.insert(row.owner);
            held.read.insert(row.home_id.clone());
        }
        let host = process(
            self.host.pid,
            self.host.started,
            None,
            "C:/Programs/T3 Code/T3 Code (Beta).exe",
        );
        let processes: Vec<_> = std::iter::once(host)
            .chain(visible.iter().chain(unread).map(|row| {
                process(
                    row.owner.pid,
                    row.owner.started,
                    Some(self.host.pid),
                    "claude.exe",
                )
            }))
            .collect();
        let mut helpers = t3_pass(
            &mut self.state,
            &mut self.history,
            self.home.path(),
            visible,
            &processes,
            &held,
            at_ms,
        );
        if unread.is_some() {
            // A CLI process with no row can appear as a separate helper.
            helpers.retain(|label| label.starts_with("T3 Code thread"));
        }
        (helpers, lifecycle(&self.history))
    }
}

/// The lead's next turn gives no lifecycle event, even when it stays
/// queued past the usual handoff time. The delegate still ends.
#[test]
fn a_t3_code_thread_waits_as_a_helper_and_comes_back_without_events() {
    let mut handoff = Handoff::new();
    let both = [
        t3_row("lead", "lead-session", 30, RowKind::Session),
        t3_row("delegate", "claude-session", 20, RowKind::Session),
    ];
    let back = t3_row("lead again", "lead-session", 31, RowKind::Session);
    assert_eq!(handoff.pass(&both, None, 1), (vec![], vec![]));
    let waiting = vec!["T3 Code thread · waiting for 1 delegate".to_owned()];
    assert_eq!(handoff.pass(&both[1..], None, 2), (waiting, vec![]));
    handoff.update(
        "UPDATE orchestration_v2_projection_subagents SET status = 'completed'
           WHERE subagent_id = 's1';
         UPDATE orchestration_v2_projection_runs SET status = 'completed'
           WHERE run_id = 'r1';
         INSERT INTO orchestration_v2_projection_runs VALUES ('r9', 'lead', 'queued');",
    );
    let ended = vec![(EventKind::Ended, both[1].id.clone(), 3)];
    assert_eq!(handoff.pass(&[], None, 3), (vec![], ended.clone()));
    let late = 3 * GRACE.as_millis() as u64;
    assert_eq!(handoff.pass(&[], None, late), (vec![], ended.clone()));
    assert_eq!(handoff.pass(&[back], None, late + 1), (vec![], ended));
}

#[test]
fn a_held_process_hides_its_own_thread_but_not_an_unrelated_handoff() {
    let mut handoff = Handoff::new();
    let all = [
        t3_row("lead", "lead-session", 30, RowKind::Session),
        t3_row("delegate", "claude-session", 20, RowKind::Session),
        t3_row("other", "other-session", 40, RowKind::Session),
    ];
    let quiet = (vec![], vec![]);
    assert_eq!(handoff.pass(&all, None, 1), quiet);
    // The lead might still have a row. Its delegate cannot make it a helper.
    assert_eq!(handoff.pass(&all[1..], Some(&all[0]), 2), quiet);
    // Now the lead is gone and only the unrelated process is uncertain.
    let waiting = vec!["T3 Code thread · waiting for 1 delegate".to_owned()];
    assert_eq!(
        handoff.pass(&all[1..2], Some(&all[2]), 3),
        (waiting, vec![])
    );
    // A lead turn can come and go without a visible lead row. It
    // does not finish the running delegate, even through a gap.
    let late = 3 + GRACE.as_millis() as u64;
    assert_eq!(handoff.pass(&all[2..], Some(&all[1]), late), quiet);
    handoff.update("INSERT INTO orchestration_v2_projection_runs VALUES ('r9', 'lead', 'queued')");
    assert_eq!(handoff.pass(&all[2..], Some(&all[1]), late + 1), quiet);
    handoff
        .update("UPDATE orchestration_v2_projection_runs SET status='completed' WHERE run_id='r9'");
    assert_eq!(handoff.pass(&all[2..], Some(&all[1]), late * 2), quiet);
    assert_eq!(handoff.pass(&all, None, late * 2 + 1), quiet);
}

#[test]
fn a_replaced_delegate_needs_a_row_to_establish_another_wait() {
    let all = [
        t3_row("lead", "lead-session", 30, RowKind::Session),
        t3_row("first", "claude-session", 20, RowKind::Session),
        t3_row("next", "replacement", 40, RowKind::Session),
    ];
    let mut handoff = Handoff::new();
    let waiting = (
        vec!["T3 Code thread · waiting for 1 delegate".to_owned()],
        vec![],
    );
    assert_eq!(handoff.pass(&all, None, 1), (vec![], vec![]));
    assert_eq!(handoff.pass(&all[1..], None, 2), waiting);
    // The active session changes while the previous one is unreadable.
    handoff.update(
        "INSERT INTO orchestration_v2_projection_provider_threads
           SELECT 'next', replace(payload_json, 'claude-session', 'replacement')
             FROM orchestration_v2_projection_provider_threads WHERE provider_thread_id='p-claude';
         UPDATE orchestration_v2_projection_threads SET active_provider_thread_id='next'
           WHERE thread_id='claude'",
    );
    assert_eq!(handoff.pass(&all[2..], Some(&all[1]), 3), waiting);
    // Switching back cannot reuse evidence from the first wait.
    handoff.update(
        "UPDATE orchestration_v2_projection_threads SET active_provider_thread_id='p-claude'
           WHERE thread_id='claude'",
    );
    let end = 3 + GRACE.as_millis() as u64;
    let ended = (EventKind::Ended, all[0].id.clone(), end);
    assert_eq!(
        handoff.pass(&all[2..], Some(&all[1]), end),
        (vec![], vec![ended])
    );
}

#[test]
fn a_broken_link_cannot_survive_a_gap_in_both_homes() {
    let both = [
        t3_row("lead", "lead-session", 30, RowKind::Session),
        Agent {
            home_id: "another".into(),
            ..t3_row("delegate", "claude-session", 20, RowKind::Session)
        },
    ];
    let end = 2 + GRACE.as_millis() as u64;
    for interrupted in [false, true] {
        let mut handoff = Handoff::new();
        assert_eq!(handoff.pass(&both, None, 1), (vec![], vec![]));
        assert_eq!(handoff.pass(&both[1..], None, 2).0.len(), 1);
        handoff.unread_homes = both.iter().map(|row| row.home_id.clone()).collect();
        if interrupted {
            handoff.update(
                "UPDATE orchestration_v2_projection_threads SET archived_at='now' WHERE thread_id='claude'",
            );
        }
        assert_eq!(handoff.pass(&[], None, 9_002), (vec![], vec![]));
        handoff.update(
            "UPDATE orchestration_v2_projection_threads SET archived_at=NULL WHERE thread_id='claude'",
        );
        // Only the lead's home comes back. An uninterrupted link can
        // still cover the gap, a reopened one needs a visible delegate.
        handoff.unread_homes.remove(&both[0].home_id);
        let mut expected = Vec::new();
        if interrupted {
            expected.push((EventKind::Ended, both[0].id.clone(), end));
        }
        assert_eq!(handoff.pass(&[], None, end), (vec![], expected.clone()));
        handoff.unread_homes.clear();
        if interrupted {
            expected.insert(0, (EventKind::Started, both[0].id.clone(), end + 1));
        }
        assert_eq!(handoff.pass(&both, None, end + 1), (vec![], expected));
    }
}

fn handoff_rows() -> [Agent; 2] {
    [
        t3_row("lead", "lead-session", 30, RowKind::Session),
        Agent {
            home_id: "another".into(),
            ..t3_row("delegate", "claude-session", 20, RowKind::Session)
        },
    ]
}

#[test]
fn a_cached_wait_cannot_move_to_another_host_after_a_partial_pass() {
    let both = handoff_rows();
    for restarted in [false, true] {
        let mut handoff = Handoff::new();
        handoff.pass(&both, None, 1_000);
        assert_eq!(handoff.pass(&both[1..], None, 2_000).0.len(), 1);
        // The thread database still confirms the link, but this pass
        // cannot see the delegate or verify a host for it.
        handoff.unread_homes.insert(both[1].home_id.clone());
        assert_eq!(handoff.pass(&[], None, 3_000), (vec![], vec![]));
        handoff.unread_homes.clear();
        handoff.update("PRAGMA journal_mode = DELETE");
        if restarted {
            handoff.host.started += 1;
        }
        let back = [
            t3_row("back", "lead-session", 31, RowKind::Session),
            Agent {
                home_id: both[1].home_id.clone(),
                ..t3_row("delegate", "claude-session", 21, RowKind::Session)
            },
        ];
        let (helpers, events) = handoff.pass(&back[1..], None, 4_000);
        assert_eq!(helpers.len(), usize::from(!restarted));
        let ended = (EventKind::Ended, both[0].id.clone(), 4_000);
        assert_eq!(events.contains(&ended), restarted);
        let (_, events) = handoff.pass(&back, None, 5_000);
        let started = (EventKind::Started, back[0].id.clone(), 5_000);
        assert_eq!(events.contains(&started), restarted);
    }
}

#[test]
fn a_cached_wait_needs_the_new_host_verified_during_a_lead_gap() {
    let both = handoff_rows();
    let new = [Agent {
        home_id: both[1].home_id.clone(),
        ..t3_row("new", "claude-session", 21, RowKind::Session)
    }];
    for verified in [false, true] {
        let mut handoff = Handoff::new();
        handoff.pass(&both, None, 1_000);
        assert_eq!(handoff.pass(&both[1..], None, 2_000).0.len(), 1);
        // The thread link stays active on a fresh read. Only a
        // visible delegate can establish its new process.
        handoff.host.started += 1;
        handoff.unread_homes.insert(both[0].home_id.clone());
        let visible = if verified { &new[..] } else { &[] };
        assert!(handoff.pass(visible, None, 3_000).0.is_empty());
        handoff.unread_homes.clear();
        handoff.update("PRAGMA journal_mode = DELETE");
        let ended = (EventKind::Ended, both[0].id.clone(), 4_000);
        for at in [4_000, 5_000] {
            let (helpers, events) = handoff.pass(&new, None, at);
            assert_eq!(events.contains(&ended), !verified);
            assert_eq!(helpers.len(), usize::from(verified));
        }
        handoff.unread_homes.insert(new[0].home_id.clone());
        let (_, events) = handoff.pass(&[], None, 6_000);
        assert_eq!(
            events.iter().filter(|e| e.1 == both[0].id).count(),
            usize::from(!verified)
        );
    }
}

#[test]
fn a_cached_wait_is_not_extended_by_a_delegate_with_no_verified_host() {
    use crate::providers::t3_code::tests::{expire_answer, process};
    let both = handoff_rows();
    let mut h = Handoff::new();
    h.pass(&both, None, 1_000);
    assert_eq!(h.pass(&both[1..], None, 2_000).0.len(), 1);
    // A visible row without a process link cannot confirm anything
    // about a wait while the lead's home is hidden.
    let host = process(
        T3_HOST.pid,
        T3_HOST.started,
        None,
        "C:/Programs/T3 Code/T3 Code (Beta).exe",
    );
    let owner = both[1].owner;
    let delegate = process(owner.pid, owner.started, None, "claude.exe");
    let mut held = Held::default();
    held.homes.insert(both[0].home_id.clone());
    t3_pass(
        &mut h.state,
        &mut h.history,
        h.home.path(),
        &both[1..],
        &[host, delegate],
        &held,
        29_000,
    );
    h.update("PRAGMA journal_mode = DELETE");
    expire_answer(&mut h.state);
    h.unread_homes.insert(both[1].home_id.clone());
    let deadline = 2_000 + GRACE.as_millis() as u64;
    let ended = (EventKind::Ended, both[0].id.clone(), deadline);
    assert_eq!(h.pass(&[], None, deadline), (vec![], vec![ended]));
}

#[test]
fn a_cached_wait_starts_grace_at_the_last_read_even_when_first_parked_later() {
    let both = handoff_rows();
    let mut handoff = Handoff::new();
    handoff.pass(&both, None, 1_000);
    handoff.update("PRAGMA journal_mode = DELETE");
    assert_eq!(handoff.pass(&both[1..], None, 11_000).0.len(), 1);
    let deadline = 1_000 + GRACE.as_millis() as u64;
    handoff.unread_homes.insert(both[1].home_id.clone());
    assert_eq!(handoff.pass(&[], None, deadline - 1), (vec![], vec![]));
    crate::providers::t3_code::tests::expire_answer(&mut handoff.state);
    let ended = (EventKind::Ended, both[0].id.clone(), deadline);
    assert_eq!(handoff.pass(&[], None, deadline), (vec![], vec![ended]));
}

#[test]
fn a_confirmed_link_renews_grace_even_while_both_homes_are_unreadable() {
    let both = handoff_rows();
    let grace = GRACE.as_millis() as u64;
    let mut handoff = Handoff::new();
    let quiet = (vec![], vec![]);
    assert_eq!(handoff.pass(&both, None, 1), quiet);
    assert_eq!(handoff.pass(&both[1..], None, 2).0.len(), 1);
    handoff.unread_homes = both.iter().map(|row| row.home_id.clone()).collect();
    for at in [grace, 2 * grace] {
        assert_eq!(handoff.pass(&[], None, at), quiet);
    }
    // The lead's home comes back just as T3 Code stops answering.
    // A cached answer cannot push the last confirmation forward.
    handoff.unread_homes.remove(&both[0].home_id);
    handoff.update("PRAGMA journal_mode = DELETE");
    assert_eq!(handoff.pass(&[], None, 2 * grace + 500), quiet);
    crate::providers::t3_code::tests::expire_answer(&mut handoff.state);
    assert_eq!(handoff.pass(&[], None, 3 * grace - 1), quiet);
    let ended = (EventKind::Ended, both[0].id.clone(), 3 * grace);
    assert_eq!(handoff.pass(&[], None, 3 * grace), (vec![], vec![ended]));
}

#[test]
fn an_unreadable_delegate_cannot_extend_a_handoff_without_a_t3_code_answer() {
    let both = [
        t3_row("lead", "lead-session", 30, RowKind::Session),
        t3_row("delegate", "claude-session", 20, RowKind::Session),
    ];
    let grace = GRACE.as_millis() as u64;
    for missing in [true, false] {
        let mut handoff = Handoff::new();
        let quiet = (vec![], vec![]);
        assert_eq!(handoff.pass(&both, None, 1), quiet);
        assert_eq!(handoff.pass(&both[1..], None, 2).0.len(), 1);
        if missing {
            std::fs::remove_file(&handoff.db).unwrap();
        } else {
            handoff.update("PRAGMA journal_mode = DELETE");
        }
        let gap = Some(&both[1]);
        assert_eq!(handoff.pass(&[], gap, grace + 1), quiet);
        if !missing {
            crate::providers::t3_code::tests::expire_answer(&mut handoff.state);
        }
        let ended = (EventKind::Ended, both[0].id.clone(), grace + 2);
        assert_eq!(
            handoff.pass(&[], gap, grace + 2),
            (vec![], vec![ended.clone()])
        );
        assert_eq!(
            handoff.pass(&[], gap, grace * 3),
            (vec![], vec![ended.clone()])
        );
        let back = (EventKind::Started, both[0].id.clone(), grace * 3 + 1);
        assert_eq!(
            handoff.pass(&both, None, grace * 3 + 1),
            (vec![], vec![back, ended])
        );
    }
}

#[test]
fn a_finished_handoff_ends_even_while_the_delegate_is_unreadable() {
    let both = [
        t3_row("lead", "lead-session", 30, RowKind::Session),
        t3_row("delegate", "claude-session", 20, RowKind::Session),
    ];
    for finish in [
        "UPDATE orchestration_v2_projection_runs SET status='completed' WHERE run_id='r1'",
        "UPDATE orchestration_v2_projection_subagents SET status='completed' WHERE subagent_id='s1'",
        "UPDATE orchestration_v2_projection_threads SET archived_at='now' WHERE thread_id='lead'",
    ] {
        let mut handoff = Handoff::new();
        assert_eq!(handoff.pass(&both, None, 1), (vec![], vec![]));
        let waiting = vec!["T3 Code thread · waiting for 1 delegate".to_owned()];
        assert_eq!(handoff.pass(&both[1..], None, 2), (waiting, vec![]));
        // The last fresh read with the link still active starts the
        // grace period, even when the delegate's row is missing.
        let grace = GRACE.as_millis() as u64;
        let gap = Some(&both[1]);
        assert_eq!(handoff.pass(&[], gap, grace), (vec![], vec![]));
        handoff.update(finish);
        assert_eq!(handoff.pass(&[], gap, 2 * grace - 1), (vec![], vec![]));
        let ended = (EventKind::Ended, both[0].id.clone(), 2 * grace);
        assert_eq!(
            handoff.pass(&[], gap, 2 * grace),
            (vec![], vec![ended]),
            "{finish}"
        );
    }
}

#[test]
fn missing_evidence_is_not_a_confirmed_exit() {
    let mut history = History::default();
    history.observe(
        &crate::demo::snapshot().agents,
        1,
        false,
        &Held::default(),
        &Paused::default(),
    );
    history.observe(&[], 2, false, &Held::default(), &Paused::default());
    assert!(history.events().iter().all(|e| e.kind == EventKind::Ended));
}
