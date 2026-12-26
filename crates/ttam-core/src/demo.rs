//! Synthetic demo data. Invented values only: no processes, transcripts,
//! homes or account caches are read.
//!
//! One fixture serves `--demo`, the UI golden frames and the review exports.
//! The PLAN scenarios in `accounts` vary the homes and readings. The
//! scenarios in `variants` change the sessions too, so each runs `finish`
//! again to derive actions and history from the new set of sessions.
//!
//! Row IDs are short synthetic strings rather than the collector's
//! composite form: they are opaque to consumers, and the golden frames
//! depend on them (the spinner phase is derived from the row ID).

mod accounts;
mod agents;
mod history;
mod variants;

pub use accounts::{accounts_at, many_accounts, plan_states_at};
pub use variants::{overflow_at, wide_at, with_providers_at};

use crate::model::*;

/// The frozen clock used by exports and golden frames: 2026-11-11 08:30:00 UTC.
pub const FROZEN_NOW_MS: u64 = 1_794_385_800_000;
/// The user home that the demo's homes and projects are in.
pub const HOME: &str = "/home/demo";

const MB: u64 = 1024 * 1024;
const S: u64 = 1000;
const MIN: u64 = 60 * S;
const HOUR: u64 = 60 * MIN;
const DAY: u64 = 24 * HOUR;

/// The settings of `--demo`, which reads no configuration file and no
/// home, and queries no account.
pub fn config(interval: std::time::Duration) -> crate::settings::Settings {
    crate::settings::Settings {
        homes: PerProvider::default(),
        interval,
        diagnostics: vec![],
        live_usage: Some(false),
        keychain: false,
        requests: true,
        programs: true,
        queries: PerProvider::default(),
    }
}

/// Demo data relative to the current time, so ages in `--demo` start fresh.
pub fn snapshot() -> Snapshot {
    snapshot_at(now_ms())
}

fn key(pid: u32) -> ProcessKey {
    ProcessKey {
        pid,
        started: 7_000 + u64::from(pid),
    }
}

/// The demo's configured homes: label and synthetic POSIX path.
const HOMES: [(Provider, &str, &str); 4] = [
    (Provider::Claude, "claude", "/home/demo/.claude"),
    (Provider::Codex, "codex-work", "/home/demo/.codex-work"),
    (
        Provider::Codex,
        "codex-personal",
        "/home/demo/.codex-personal",
    ),
    (
        Provider::Antigravity,
        "antigravity-cli",
        "/home/demo/.gemini/antigravity-cli",
    ),
];

fn home_id(provider: Provider, label: &str) -> String {
    let (_, _, path) = HOMES
        .iter()
        .find(|(p, l, _)| *p == provider && *l == label)
        .expect("demo rows use configured homes");
    crate::wire::home_id_in_style(provider, path, false)
}

/// An invented usage window, its kind from its length.
pub fn window(
    scope: Option<&str>,
    used_percent: f64,
    minutes: u64,
    resets_at_ms: Option<u64>,
    observed_at_ms: u64,
) -> UsageWindow {
    UsageWindow {
        scope: scope.map(str::to_owned),
        kind: WindowKind::of_minutes(minutes),
        label: None,
        used_percent,
        window_minutes: Some(minutes),
        resets_at_ms,
        limited: None,
        observed_at_ms,
        earlier: None,
    }
}

/// The branch that the demo's repository around `path` has checked out.
fn demo_branch(path: &str) -> Option<String> {
    let repositories = [
        (WORKTREE, "feature/wide-layout"),
        ("~/Projects/garden", "main"),
        ("~/Projects/atlas", "rust-tile-cache"),
        ("~/Dev/Bookstore", "main"),
        ("~/Dev/api", "docs/openapi"),
        ("~/Dev/firmware", "fix/pairing-timeout"),
        ("~/Dev/release", "release/1.4"),
        ("~/Dev/uploader", "fix/flaky-upload"),
        ("~/Dev/billing", "main"),
        ("~/Dev/atlas", "release/1.4"),
    ];
    let mut of = repositories.iter().filter(|(top, _)| path.starts_with(top));
    of.next().map(|&(_, branch)| branch.into())
}

/// The folder of a session that T3 Code runs in a worktree of its own.
const WORKTREE: &str = "~/.t3/worktrees/ttam/t3-5e1f0c2d";

/// The evidence a provider records for a demo row's surface, worded as the
/// providers do.
fn demo_surface_source(provider: Provider, surface: &str) -> String {
    match (provider, surface) {
        (Provider::Claude, _) => format!("Claude session registration entrypoint {surface:?}"),
        (Provider::Codex, "app-server") => "Codex thread row source \"vscode\", which the \
             app-server writes for every client; no originator"
            .into(),
        (Provider::Codex, "t3-code") => "Codex thread row originator \"T3 Code\"".into(),
        (Provider::Codex, "exec") => "Codex thread row originator \"codex_exec\"".into(),
        (Provider::Codex, _) => "Codex thread row originator \"codex-tui\"".into(),
        (Provider::Antigravity, "cli") => "agy process without a subcommand".into(),
        (Provider::Antigravity, _) => format!("agy acp server started by {surface:?}"),
        // The demo has no Cursor or Grok row: `with_providers_at` writes its
        // own.
        (Provider::Cursor | Provider::Grok, _) => String::new(),
    }
}

/// The terminal demo's pass after `last`, at `now`: the fixture made again
/// at `now`, so that each pass begins with the ages that the demo intends, as
/// each pass of `ttam web --demo` does.
pub fn next_at(last: &Snapshot, now: u64) -> Snapshot {
    let mut snapshot = snapshot_at(now);
    snapshot.generation = last.generation + 1;
    snapshot
}

/// The demo fixture with every timestamp relative to `now`.
pub fn snapshot_at(now: u64) -> Snapshot {
    let mut s = Snapshot::empty();
    s.captured_at_ms = now;
    s.generation = 1834;
    s.collection_ms = 38;
    s.host = "demo-host".into();
    s.load_average = Some([1.34, 2.31, 6.54]);
    s.homes = HOMES
        .iter()
        .map(|&(provider, label, path)| HomeInfo {
            id: crate::wire::home_id_in_style(provider, path, false),
            provider,
            label: label.into(),
            path: path.into(),
            present: Some(true),
        })
        .collect();
    s.agents = agents::at(now);
    for (pid, cpu, rss, history) in [
        (
            41230,
            23.4,
            412,
            &[
                3.0, 8.0, 12.0, 30.0, 22.0, 18.0, 26.0, 40.0, 31.0, 24.0, 19.0, 23.4,
            ][..],
        ),
        (3812, 0.0, 380, &[0.0; 12][..]),
        (5520, 2.1, 290, &[1.0, 4.0, 2.0, 2.0, 3.0, 1.0, 2.1][..]),
        (5120, 0.0, 150, &[0.4, 0.0, 0.0][..]),
        (6001, 0.1, 210, &[0.0, 0.1][..]),
        (9001, 0.4, 170, &[0.0, 1.0, 0.4][..]),
        (7801, 6.8, 220, &[2.0, 5.0, 9.0, 4.0, 7.0, 8.0, 6.8][..]),
        (7700, 1.2, 340, &[0.8, 1.5, 3.9, 1.1, 1.2][..]),
        (8420, 0.0, 160, &[0.3, 0.0, 0.0, 0.0][..]),
        (8810, 4.6, 270, &[1.2, 3.4, 5.8, 4.1, 6.2, 4.6][..]),
    ] {
        s.resources.push(ResourceUsage {
            owner: key(pid),
            cpu_percent: Some(cpu),
            rss_bytes: rss * MB,
            cpu_history: history.to_vec(),
        });
    }
    // App servers host the VS Code thread and the three threads of 7700,
    // and an `agy acp` server the session T3 Code started and its subagent.
    for agent in &s.agents {
        let owner = match agent.owner.pid {
            7700 | 7801 => crate::model::OwnerProcess::host("Codex app server"),
            8810 => crate::model::OwnerProcess::host("Antigravity ACP server"),
            _ => crate::model::OwnerProcess::cli(agent.provider),
        };
        s.owners.insert(agent.owner, owner);
    }
    for (pid, label, detail, provider, rss) in [
        (
            7802,
            "Codex app server",
            Some("VS Code · no loaded threads"),
            Provider::Codex,
            260,
        ),
        (7690, "Codex daemon supervisor", None, Provider::Codex, 24),
        (7740, "Codex node launcher", None, Provider::Codex, 52),
        (
            4410,
            "Claude CLI",
            Some("no session registration"),
            Provider::Claude,
            96,
        ),
        (
            4420,
            "Claude CLI",
            Some("no prompt seen, sdk-cli session"),
            Provider::Claude,
            188,
        ),
    ] {
        s.helpers.push(Helper {
            owner: key(pid),
            label: label.into(),
            detail: detail.map(str::to_owned),
            provider: Some(provider),
            cpu_percent: Some(0.0),
            cpu_history: if pid == 7802 {
                vec![0.4, 8.5, 1.0, 0.0]
            } else {
                vec![0.0; 4]
            },
            rss_bytes: rss * MB,
        });
    }
    s.diagnostics = vec![
        Diagnostic::info(
            "demo",
            "Synthetic data. No agent files or processes were read.",
        ),
        Diagnostic::warning(
            "claude:claude",
            "1 workflow member has an unverified transcript identity; it is omitted.",
        ),
        Diagnostic::warning(
            "codex:codex-work",
            "TTAM cannot tell if a session is working: the turn database has no entry for it.",
        ),
        Diagnostic::info(
            "plan usage",
            "Live usage is off here; this reading comes from cached usage.",
        ),
        Diagnostic::info(
            "antigravity:antigravity-cli",
            "Idle sessions of 1 agy acp process are not shown: agy lets an idle \
             conversation go after about 30 seconds, and an ACP session leaves nothing else \
             that ties it to its process.",
        ),
    ];
    s.account_usage = accounts::at(now);
    finish(&mut s, now);
    s
}

fn finish(s: &mut Snapshot, now: u64) {
    crate::kill::list_actions(s, &[]);
    history::fill(s, now);
}

fn fnv(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    }) & 0xffff_ffff_ffff
}

#[cfg(test)]
mod tests {
    use super::*;

    /// However long the terminal demo runs, each pass shows its accounts as
    /// the demo intends: a row of any provider it shows live is under five
    /// minutes old at the pass, says no error and names a live source, as
    /// live means.
    #[test]
    fn a_later_demo_pass_keeps_its_live_readings_live_and_fresh() {
        let first = snapshot_at(FROZEN_NOW_MS);
        let later = next_at(&first, FROZEN_NOW_MS + 60 * MIN);
        assert_eq!(later.generation, first.generation + 1);
        let live = |s: &Snapshot| -> Vec<u64> {
            s.account_usage
                .iter()
                .filter(|row| row.status.live)
                .inspect(|row| {
                    assert!(row.status.error.is_none(), "{row:?}");
                    assert!(row.source.starts_with("live "), "{row:?}");
                })
                .map(|row| s.captured_at_ms - row.observed_at_ms.unwrap())
                .collect()
        };
        let ages = live(&first);
        assert!(!ages.is_empty());
        assert_eq!(live(&later), ages);
        assert!(ages.iter().all(|&age| age < 5 * MIN), "{ages:?}");
    }

    /// A demo made from another says the same of the rows they share.
    #[test]
    fn every_demo_has_the_same_output() {
        let now = FROZEN_NOW_MS;
        let first = snapshot_at(now);
        for s in [with_providers_at(now), wide_at(now), overflow_at(now, 30)] {
            for was in &first.agents {
                let is = s.agents.iter().find(|agent| agent.id == was.id);
                let hour = |agent: &Agent| agent.usage.output_last_hour;
                assert!(is.is_none_or(|is| hour(is) == hour(was)), "{}", was.name);
            }
        }
    }

    /// The demo shows nothing that TTAM could not know: no state began before
    /// TTAM first saw its row, and a wait only where the provider records one.
    #[test]
    fn a_demo_state_is_one_that_ttam_can_know() {
        let now = FROZEN_NOW_MS;
        for s in [
            snapshot_at(now),
            with_providers_at(now),
            wide_at(now),
            overflow_at(now, 30),
        ] {
            assert!(s.events.is_sorted_by(|a, b| a.at_ms >= b.at_ms));
            for agent in &s.agents {
                let name = &agent.name;
                let seen = s
                    .events
                    .iter()
                    .find(|event| event.kind == EventKind::Started && event.row_id == agent.id);
                let start = agent.started_at_ms.max(seen.map(|event| event.at_ms));
                let states = agent.timeline.iter().map(|stretch| stretch.since_ms);
                for at in states
                    .chain(agent.activity_since_ms)
                    .chain(agent.last_activity_ms)
                {
                    assert!(start.is_none_or(|start| start <= at) && at <= now, "{name}");
                }
                let waits = matches!(agent.provider, Provider::Claude | Provider::Grok);
                assert!(waits || agent.activity != Activity::Waiting, "{name}");
            }
        }
    }
}
