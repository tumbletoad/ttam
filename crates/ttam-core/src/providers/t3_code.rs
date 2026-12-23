//! T3 Code threads that wait for the delegate threads they started.
//!
//! T3 Code ends a thread's provider process when the thread has been idle
//! for a while, also while delegates it started still run, and starts it
//! again for the thread's next turn (docs/design.md). Such a thread is a
//! helper of the T3 Code process, not an agent, and its row neither ends nor
//! starts again meanwhile. T3 Code's own database says which threads are
//! open and which turns are under way; the delegates' own rows prove that
//! they run.

use super::database::{self, Unread};
use crate::model::{Agent, Diagnostic, ProcessInfo, ProcessKey, Provider, RowKind};
use rusqlite::Connection;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A thread by its provider and session (Claude) or thread (Codex) ID, the
/// conversation of its rows.
pub(crate) type Thread = (Provider, String);

/// What T3 Code's state says of the threads of a pass that have no row.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Paused {
    /// The threads that wait for delegates that run.
    pub waiting: Vec<Waiting>,
    /// The threads whose turn is under way: a waiting thread whose last
    /// delegate finished is between its delegate and its next process.
    pub resuming: HashSet<Thread>,
    /// The T3 Code processes of the pass.
    pub hosts: HashSet<ProcessKey>,
    /// Sessions whose rows might be absent only because their homes
    /// could not be read or identified.
    pub unread: HashSet<Thread>,
    /// Active links with an unread lead or delegate. They can sustain a
    /// previous wait, never show one.
    pub held_delegates: HashMap<Thread, HashSet<Thread>>,
    /// The answer is this pass's own read, not the last one standing in for
    /// a read that failed: only a fresh answer renews a parked row.
    pub fresh: bool,
}

/// Whether `agent` may be the row of its thread in T3 Code: a session whose
/// surface is T3 Code or not known yet. The same conversation opened in a
/// terminal is another row and never stands for the thread.
pub(crate) fn may_be_hosted(agent: &Agent) -> bool {
    agent.kind == RowKind::Session && agent.surface.as_deref().is_none_or(|s| s == SURFACE)
}

/// A thread whose provider process is gone while delegates it started run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Waiting {
    pub thread: Thread,
    /// The T3 Code process that runs the delegates' processes.
    pub host: ProcessKey,
    /// The delegates that have a row.
    pub delegates: HashSet<Thread>,
}

/// A turn under way in an open thread, and the open thread that started it
/// as a delegate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Turn {
    pub thread: Thread,
    pub lead: Option<Thread>,
}

/// The surface of a row that T3 Code hosts.
pub(crate) const SURFACE: &str = "t3-code";

/// How long one pass may spend on T3 Code's database.
const BUDGET: Duration = Duration::from_millis(500);

/// How long T3 Code's last word on a thread stands without a new one, while
/// the T3 Code process that hosts it runs: through reads that fail, and
/// through passes between a delegate's last row and its lead's next turn.
/// Reads failed at most two passes in a row, and a lead's next turn is
/// requested within a second of its last delegate (docs/design.md), so this
/// covers a few passes at the slowest pace.
pub(crate) const GRACE: Duration = Duration::from_secs(30);

/// T3 Code's state, as its latest read answered.
#[derive(Default)]
pub(crate) struct T3Code {
    last: Option<Answer>,
    /// An unread home can hide a verified wait even when the thread
    /// database answers. A later cached read cannot move it to a new host.
    wait_hosts: HashMap<Thread, ProcessKey>,
}

/// A read that answered, which stands for a while when a read fails: T3
/// Code writes so often that a read can see a change twice.
struct Answer {
    turns: Vec<Turn>,
    at: Instant,
    /// Only these processes were present when the database answered.
    hosts: HashSet<ProcessKey>,
}

impl T3Code {
    /// The paused threads of this pass. T3 Code's database is read only
    /// while a row that T3 Code hosts is live or `parked`: a waiting thread
    /// needs a delegate that has a row, and a parked one may be resuming.
    pub(crate) fn paused(
        &mut self,
        user_home: Option<&Path>,
        agents: &[Agent],
        parked: bool,
        mut unread: HashSet<Thread>,
        processes: &[ProcessInfo],
        diagnostics: &mut Vec<Diagnostic>,
    ) -> Paused {
        let hosts: HashSet<ProcessKey> = processes
            .iter()
            .filter(|p| crate::platform::is_t3_code(p))
            .map(|p| p.key)
            .collect();
        let none = |hosts, unread| Paused {
            hosts,
            unread,
            ..Paused::default()
        };
        // A partial home can still have verified rows. A current row
        // takes precedence over uncertainty about a previous one.
        if !unread.is_empty() {
            for a in agents.iter().filter(|a| may_be_hosted(a)) {
                unread.remove(&(a.provider, a.conversation.session_id.clone()));
            }
        }
        let hosted = parked || agents.iter().any(|a| a.surface.as_deref() == Some(SURFACE));
        let Some(path) = user_home.map(database_path).filter(|_| hosted) else {
            if unread.is_empty() {
                self.last = None;
                self.wait_hosts.clear();
            }
            return none(hosts, unread);
        };
        let read = crate::watch::reading(crate::watch::Subject::File(&path), || {
            if !path.is_file() {
                return Err(None);
            }
            turns(&path, Instant::now() + BUDGET).map_err(Some)
        });
        let fresh = read.is_ok();
        const NO_WAIT: &str = "TTAM cannot confirm waits for delegates. If a thread's home is unreadable, TTAM still defers its end.";
        match read {
            Ok(turns) => {
                self.last = Some(Answer {
                    turns,
                    at: Instant::now(),
                    hosts: hosts.clone(),
                });
            }
            Err(None) => {
                self.last = None;
                diagnostics.push(Diagnostic::info(
                    "t3 code",
                    format!(
                        "T3 Code's thread state was not found in its default folder. {NO_WAIT}"
                    ),
                ));
            }
            Err(Some(why)) => {
                let why = match why {
                    Unread::Failed => "T3 Code's thread state could not be read",
                    Unread::Changing => "T3 Code's thread state changed during each read",
                    Unread::NotWal => "T3 Code's thread state is not in WAL mode",
                };
                let stands = self.last.as_ref().is_some_and(|last| {
                    last.at.elapsed() < GRACE && !last.hosts.is_disjoint(&hosts)
                });
                let note = if stands {
                    format!("{why}. Its last answer stands only on matching T3 Code processes.")
                } else {
                    self.last = None;
                    format!(
                        "{why}. No answer from the last {} seconds still applies. {NO_WAIT}",
                        GRACE.as_secs()
                    )
                };
                diagnostics.push(Diagnostic::info("t3 code", note));
            }
        }
        let Some(last) = &self.last else {
            return none(hosts, unread);
        };
        // Check before counting. A delegate that moved must not hide a
        // second delegate still on the original host.
        let accepts = |lead: &Thread, owner| {
            fresh
                || host_of(owner, processes).is_some_and(|host| {
                    last.hosts.contains(&host)
                        && self.wait_hosts.get(lead).is_none_or(|&known| known == host)
                })
        };
        let row = row_owner(agents);
        let (mut paused, unhosted) = decide(&last.turns, &row, processes, unread, accepts);
        if fresh {
            self.wait_hosts
                .retain(|lead, _| paused.held_delegates.contains_key(lead));
            // A wait can begin between database reads. While the lead
            // still has a row, remember where its delegates must run.
            let leads: HashSet<_> = last.turns.iter().filter_map(|t| t.lead.as_ref()).collect();
            for lead in leads {
                if let Some(host) = row(lead).and_then(|owner| host_of(owner, processes)) {
                    self.wait_hosts.insert(lead.clone(), host);
                }
            }
        }
        self.wait_hosts
            .extend(paused.waiting.iter().map(|w| (w.thread.clone(), w.host)));
        if unhosted {
            diagnostics.push(Diagnostic::info(
                "t3 code",
                "A T3 Code thread waits for its delegates, but the T3 Code process that runs them was not found, so its row ends.",
            ));
        }
        paused.hosts = hosts;
        paused.fresh = fresh;
        paused
    }
}

/// T3 Code's database in the user's home.
fn database_path(user_home: &Path) -> PathBuf {
    user_home
        .join(".t3")
        .join("userdata")
        .join("statev2.sqlite")
}

fn row_owner(agents: &[Agent]) -> impl Fn(&Thread) -> Option<ProcessKey> + '_ {
    let rows: HashMap<(Provider, &str), ProcessKey> = agents
        .iter()
        .filter(|a| may_be_hosted(a))
        .map(|a| {
            let id = (a.conversation.provider, a.conversation.session_id.as_str());
            (id, a.owner)
        })
        .collect();
    move |(provider, id)| rows.get(&(*provider, id.as_str())).copied()
}

/// Decide which threads wait for visible delegates and which may be
/// resuming. The flag reports a wait with no verified T3 Code host.
fn decide(
    turns: &[Turn],
    row: impl Fn(&Thread) -> Option<ProcessKey>,
    processes: &[ProcessInfo],
    unread: HashSet<Thread>,
    accepts: impl Fn(&Thread, ProcessKey) -> bool,
) -> (Paused, bool) {
    let mut leads: HashMap<&Thread, HashMap<&Thread, ProcessKey>> = HashMap::new();
    let mut held_delegates = HashMap::<Thread, HashSet<Thread>>::new();
    for turn in turns {
        let Some(lead) = &turn.lead else { continue };
        if row(lead).is_some() {
            continue;
        }
        match row(&turn.thread) {
            Some(owner) if !unread.contains(lead) => {
                if accepts(lead, owner) {
                    leads.entry(lead).or_default().insert(&turn.thread, owner);
                }
            }
            None if !unread.contains(&turn.thread) => {}
            _ => {
                held_delegates
                    .entry(lead.clone())
                    .or_default()
                    .insert(turn.thread.clone());
            }
        }
    }
    let mut unhosted = false;
    let mut waiting: Vec<_> = leads
        .into_iter()
        .filter_map(|(thread, delegates)| {
            let host = delegates
                .values()
                .find_map(|owner| host_of(*owner, processes));
            unhosted |= host.is_none();
            Some(Waiting {
                thread: thread.clone(),
                host: host?,
                delegates: delegates.into_keys().cloned().collect(),
            })
        })
        .collect();
    waiting.sort_by(|a, b| a.thread.1.cmp(&b.thread.1));
    let resuming = turns
        .iter()
        .filter(|turn| row(&turn.thread).is_none() && !unread.contains(&turn.thread))
        .map(|turn| turn.thread.clone())
        .collect();
    let paused = Paused {
        waiting,
        resuming,
        unread,
        held_delegates,
        ..Paused::default()
    };
    (paused, unhosted)
}

/// The T3 Code process among `owner`'s ancestors in the pass. A Codex
/// delegate's is three steps up, behind `node.exe` and `cmd.exe`
/// (docs/design.md). A parent PID names the parent only when the process
/// that holds it was created before its child.
fn host_of(owner: ProcessKey, processes: &[ProcessInfo]) -> Option<ProcessKey> {
    let mut child = processes.iter().find(|p| p.key == owner)?;
    for _ in 0..3 {
        let parent = processes
            .iter()
            .find(|p| Some(p.key.pid) == child.parent_pid && p.key.started < child.key.started)?;
        if crate::platform::is_t3_code(parent) {
            return Some(parent.key);
        }
        child = parent;
    }
    None
}

/// The turns under way in T3 Code's open threads. Each join is a lookup by
/// key or index from the runs that are not finished, of which there are
/// few, so the read stays small however long the history is.
pub(crate) fn turns(path: &Path, deadline: Instant) -> Result<Vec<Turn>, Unread> {
    database::read(path, deadline, query)
}

const QUERY: &str = "
SELECT json_extract(own.payload_json, '$.nativeThreadRef.driver'),
       json_extract(own.payload_json, '$.nativeThreadRef.nativeId'),
       json_extract(lead.payload_json, '$.nativeThreadRef.driver'),
       json_extract(lead.payload_json, '$.nativeThreadRef.nativeId')
FROM orchestration_v2_projection_runs AS run
JOIN orchestration_v2_projection_threads AS thread ON thread.thread_id = run.thread_id
JOIN orchestration_v2_projection_provider_threads AS own
  ON own.provider_thread_id = thread.active_provider_thread_id
LEFT JOIN orchestration_v2_projection_subagents AS sub
  ON sub.child_thread_id = run.thread_id AND sub.origin = 'app_owned' AND sub.status = 'running'
LEFT JOIN orchestration_v2_projection_threads AS parent
  ON parent.thread_id = sub.thread_id AND parent.archived_at IS NULL AND parent.deleted_at IS NULL
LEFT JOIN orchestration_v2_projection_provider_threads AS lead
  ON lead.provider_thread_id = parent.active_provider_thread_id
WHERE run.status IN ('queued', 'preparing', 'starting', 'running', 'waiting')
  AND thread.archived_at IS NULL AND thread.deleted_at IS NULL
LIMIT 256";

fn query(conn: &Connection) -> rusqlite::Result<Vec<Turn>> {
    let mut statement = conn.prepare(QUERY)?;
    let rows = statement.query_map([], |row| {
        let thread = |driver: usize, id: usize| -> rusqlite::Result<Option<Thread>> {
            let driver: Option<String> = row.get(driver)?;
            let id: Option<String> = row.get(id)?;
            Ok(driver.as_deref().and_then(provider).zip(id))
        };
        Ok(thread(0, 1)?.map(|own| (own, thread(2, 3))))
    })?;
    let mut found = Vec::new();
    for row in rows {
        if let Some((thread, lead)) = row? {
            found.push(Turn {
                thread,
                lead: lead?,
            });
        }
    }
    Ok(found)
}

/// The provider of a T3 Code driver.
fn provider(driver: &str) -> Option<Provider> {
    match driver {
        "claudeAgent" => Some(Provider::Claude),
        "codex" => Some(Provider::Codex),
        "antigravity" => Some(Provider::Antigravity),
        "cursor" => Some(Provider::Cursor),
        _ => None,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::model::Conversation;

    /// A T3 Code database with only the tables and columns the read uses,
    /// and invented threads.
    pub(crate) fn database(dir: &Path) -> PathBuf {
        let path = dir.join("statev2.sqlite");
        let conn = database::fixture(&path);
        conn.execute_batch(
            r#"
            CREATE TABLE orchestration_v2_projection_threads (
              thread_id TEXT PRIMARY KEY, active_provider_thread_id TEXT,
              archived_at TEXT, deleted_at TEXT);
            CREATE TABLE orchestration_v2_projection_provider_threads (
              provider_thread_id TEXT PRIMARY KEY, payload_json TEXT NOT NULL);
            CREATE TABLE orchestration_v2_projection_runs (
              run_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, status TEXT NOT NULL);
            CREATE TABLE orchestration_v2_projection_subagents (
              subagent_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL,
              child_thread_id TEXT, origin TEXT NOT NULL, status TEXT NOT NULL);
            INSERT INTO orchestration_v2_projection_threads VALUES
              ('lead', 'p-lead', NULL, NULL),
              ('archived', 'p-archived', '2026-01-02T00:00:00Z', NULL),
              ('claude', 'p-claude', NULL, NULL),
              ('codex', 'p-codex', NULL, NULL),
              ('done', 'p-done', NULL, NULL),
              ('native', 'p-native', NULL, NULL),
              ('other', 'p-other', NULL, NULL),
              ('of-archived', 'p-of-archived', NULL, NULL),
              ('resumed', 'p-resumed', NULL, NULL);
            INSERT INTO orchestration_v2_projection_provider_threads VALUES
              ('p-lead', '{"nativeThreadRef":{"driver":"claudeAgent","nativeId":"lead-session"}}'),
              ('p-archived', '{"nativeThreadRef":{"driver":"claudeAgent","nativeId":"archived-session"}}'),
              ('p-claude', '{"nativeThreadRef":{"driver":"claudeAgent","nativeId":"claude-session"}}'),
              ('p-codex', '{"nativeThreadRef":{"driver":"codex","nativeId":"codex-thread"}}'),
              ('p-done', '{"nativeThreadRef":{"driver":"claudeAgent","nativeId":"done"}}'),
              ('p-native', '{"nativeThreadRef":{"driver":"claudeAgent","nativeId":"native"}}'),
              ('p-other', '{"nativeThreadRef":{"driver":"other","nativeId":"other"}}'),
              ('p-of-archived', '{"nativeThreadRef":{"driver":"claudeAgent","nativeId":"of-archived"}}'),
              ('p-resumed', '{"nativeThreadRef":{"driver":"claudeAgent","nativeId":"resumed"}}');
            INSERT INTO orchestration_v2_projection_runs VALUES
              ('r1', 'claude', 'running'),
              ('r2', 'codex', 'waiting'),
              ('r3', 'done', 'completed'),
              ('r4', 'native', 'running'),
              ('r5', 'other', 'running'),
              ('r6', 'of-archived', 'running'),
              ('r7', 'resumed', 'queued'),
              ('r8', 'archived', 'running');
            INSERT INTO orchestration_v2_projection_subagents VALUES
              ('s1', 'lead', 'claude', 'app_owned', 'running'),
              ('s2', 'lead', 'codex', 'app_owned', 'running'),
              ('s3', 'lead', 'done', 'app_owned', 'running'),
              ('s4', 'lead', 'native', 'provider_native', 'running'),
              ('s5', 'lead', 'other', 'app_owned', 'running'),
              ('s6', 'archived', 'of-archived', 'app_owned', 'running');
            "#,
        )
        .unwrap();
        path
    }

    fn thread(provider: Provider, id: &str) -> Thread {
        (provider, id.to_owned())
    }

    #[test]
    fn turns_are_those_under_way_in_open_threads_with_their_open_lead() {
        let dir = tempfile::tempdir().unwrap();
        let path = database(dir.path());
        let mut found = turns(&path, Instant::now() + Duration::from_secs(5)).unwrap();
        found.sort_by(|a, b| a.thread.1.cmp(&b.thread.1));
        let lead = thread(Provider::Claude, "lead-session");
        let turn = |thread, lead| Turn { thread, lead };
        assert_eq!(
            found,
            [
                turn(
                    thread(Provider::Claude, "claude-session"),
                    Some(lead.clone())
                ),
                turn(thread(Provider::Codex, "codex-thread"), Some(lead)),
                turn(thread(Provider::Claude, "native"), None),
                turn(thread(Provider::Claude, "of-archived"), None),
                turn(thread(Provider::Claude, "resumed"), None),
            ]
        );
    }

    pub(crate) fn process(
        pid: u32,
        started: u64,
        parent: Option<u32>,
        executable: &str,
    ) -> ProcessInfo {
        ProcessInfo {
            key: ProcessKey { pid, started },
            parent_pid: parent,
            launcher: None,
            executable: executable.into(),
            args: Vec::new(),
            cwd: None,
            started_at_ms: 0,
            start_uncertainty_ms: 0,
            cpu_percent: None,
            rss_bytes: 0,
            suspended: false,
            provider_home: None,
        }
    }

    fn row(session: &str, owner: ProcessKey) -> Agent {
        Agent {
            conversation: Conversation::new(Provider::Claude, "claude-home", session),
            owner,
            ..crate::kill::test_support::row(session, session, owner.pid, None, RowKind::Session)
        }
    }

    #[test]
    fn a_thread_waits_while_it_has_no_row_and_a_delegate_with_a_row_runs() {
        let t3 = process(10, 1, None, "C:/Programs/T3 Code/T3 Code (Beta).exe");
        let cli = process(20, 2, Some(10), "C:/bin/claude.exe");
        let lead = thread(Provider::Claude, "lead");
        let turn = Turn {
            thread: thread(Provider::Claude, "delegate"),
            lead: Some(lead.clone()),
        };
        let delegate = row("delegate", cli.key);
        let processes = [t3.clone(), cli.clone()];
        let waiting = |agents: &[Agent], processes: &[ProcessInfo]| {
            let (paused, unhosted) = decide(
                std::slice::from_ref(&turn),
                row_owner(agents),
                processes,
                HashSet::new(),
                |_, _| true,
            );
            (paused.waiting, unhosted)
        };
        let expected = Waiting {
            thread: lead,
            host: t3.key,
            delegates: HashSet::from([turn.thread.clone()]),
        };
        let alone = std::slice::from_ref(&delegate);
        assert_eq!(waiting(alone, &processes), (vec![expected.clone()], false));
        // The thread has a row: its process runs.
        let lead = row("lead", process(30, 3, Some(10), "claude.exe").key);
        assert_eq!(
            waiting(&[delegate.clone(), lead], &processes),
            (vec![], false)
        );
        // No row shows that the delegate runs.
        assert_eq!(waiting(&[], &processes), (vec![], false));
        // The delegate's process is not T3 Code's, or its parent PID now
        // names a process created after it.
        let shell = process(10, 1, None, "C:/Windows/explorer.exe");
        assert_eq!(waiting(alone, &[shell, cli.clone()]), (vec![], true));
        let later = process(10, 5, None, "C:/Programs/T3 Code/T3 Code (Beta).exe");
        assert_eq!(waiting(alone, &[later, cli.clone()]), (vec![], true));
        // On macOS T3 Code's server, in its app bundle, starts Claude Code
        // itself.
        let app = process(
            50,
            1,
            None,
            "/Applications/T3 Code (Beta).app/Contents/MacOS/T3 Code (Beta)",
        );
        let mac_cli = process(51, 2, Some(50), "/Users/u/.local/bin/claude");
        let on_mac = [row("delegate", mac_cli.key)];
        let (paused, unhosted) = waiting(&on_mac, &[app.clone(), mac_cli]);
        assert_eq!(paused[0].host, app.key);
        assert!(!unhosted);
        // A Codex delegate, the only row, reaches T3 Code through the
        // shell and the launcher T3 Code starts it with, each created
        // before its child.
        let cmd = process(40, 4, Some(10), "C:/Windows/System32/cmd.exe");
        let node = process(41, 5, Some(40), "C:/Programs/nodejs/node.exe");
        let codex = process(42, 6, Some(41), "C:/bin/codex.exe");
        let alone = [row("delegate", codex.key)];
        let chain = [t3.clone(), cmd.clone(), node.clone(), codex.clone()];
        assert_eq!(waiting(&alone, &chain), (vec![expected], false));
        let reused = process(40, 7, Some(10), "C:/Windows/System32/cmd.exe");
        assert_eq!(waiting(&alone, &[t3, reused, node, codex]), (vec![], true));
    }

    #[test]
    fn a_thread_whose_turn_is_under_way_without_a_row_is_resuming() {
        let turns = [
            Turn {
                thread: thread(Provider::Claude, "starting"),
                lead: None,
            },
            Turn {
                thread: thread(Provider::Claude, "running"),
                lead: None,
            },
        ];
        let running = row(
            "running",
            ProcessKey {
                pid: 20,
                started: 2,
            },
        );
        let (paused, _) = decide(
            &turns,
            row_owner(&[running]),
            &[],
            HashSet::new(),
            |_, _| true,
        );
        assert_eq!(
            paused.resuming,
            HashSet::from([thread(Provider::Claude, "starting")])
        );
    }

    #[test]
    fn a_cached_wait_counts_only_the_delegates_on_its_host() {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join(".t3/userdata");
        std::fs::create_dir_all(&folder).unwrap();
        let path = database(&folder);
        let host = |pid| process(pid, 1, None, "C:/Programs/T3 Code/T3 Code (Beta).exe");
        let claude = process(20, 2, Some(10), "claude.exe");
        let mut state = T3Code::default();
        let mut pass = |parent, started, count| {
            let other = process(21, started, Some(parent), "codex.exe");
            let mut rows = [
                row("claude-session", claude.key),
                row("codex-thread", other.key),
            ];
            rows[1].conversation = Conversation::new(Provider::Codex, "codex-home", "codex-thread");
            rows[1].provider = Provider::Codex;
            let answer = state.paused(
                Some(home.path()),
                &rows[..count],
                true,
                HashSet::new(),
                &[host(10), host(11), claude.clone(), other],
                &mut Vec::new(),
            );
            assert_eq!(answer.waiting.len(), 1);
            let wait = &answer.waiting[0];
            assert_eq!(wait.host, host(10).key);
            wait.delegates.len()
        };
        assert_eq!(pass(10, 3, 2), 2);
        database::fixture(&path)
            .pragma_update(None, "journal_mode", "DELETE")
            .unwrap();
        assert_eq!(pass(11, 4, 2), 1);
        assert_eq!(pass(10, 5, 2), 2);

        // A fresh answer verifies both delegates on different hosts.
        // Losing the next read must not pick just one of the two.
        database::fixture(&path);
        assert_eq!(pass(11, 6, 2), 2);
        database::fixture(&path)
            .pragma_update(None, "journal_mode", "DELETE")
            .unwrap();
        assert_eq!(pass(11, 6, 2), 2);
        assert_eq!(pass(11, 6, 1), 1);
    }

    pub(crate) fn expire_answer(state: &mut T3Code) {
        let at = &mut state.last.as_mut().unwrap().at;
        *at = at.checked_sub(GRACE).unwrap();
    }

    #[test]
    fn the_state_is_read_while_t3_code_hosts_or_parks_a_row_and_its_last_answer_stands_a_while() {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join(".t3").join("userdata");
        std::fs::create_dir_all(&folder).unwrap();
        let path = database(&folder);
        let t3 = process(10, 1, None, "C:/Programs/T3 Code/T3 Code (Beta).exe");
        let cli = process(20, 2, Some(10), "C:/bin/claude.exe");
        let delegate = row("claude-session", cli.key);
        let hosted = Agent {
            surface: Some(SURFACE.into()),
            ..delegate.clone()
        };
        let processes = [t3.clone(), cli.clone()];
        let mut state = T3Code::default();
        let pass = |state: &mut T3Code,
                    agents: &[Agent],
                    parked,
                    lead_unread: bool,
                    processes: &[ProcessInfo]| {
            let mut diagnostics = Vec::new();
            let paused = state.paused(
                Some(home.path()),
                agents,
                parked,
                lead_unread
                    .then(|| thread(Provider::Claude, "lead-session"))
                    .into_iter()
                    .collect(),
                processes,
                &mut diagnostics,
            );
            let leads: Vec<_> = paused.waiting.into_iter().map(|w| w.thread.1).collect();
            (leads, paused.resuming.len(), diagnostics.len())
        };
        let lead = || vec![String::from("lead-session")];
        let hosted = std::slice::from_ref(&hosted);
        // No row that T3 Code hosts, none parked: nothing is read.
        let unhosted = std::slice::from_ref(&delegate);
        assert_eq!(
            pass(&mut state, unhosted, false, false, &processes),
            (vec![], 0, 0)
        );
        // A parked row alone: the state is read, and no thread waits
        // without a delegate's row.
        assert_eq!(
            pass(&mut state, &[], true, false, &processes).0,
            Vec::<String>::new()
        );
        assert_ne!(pass(&mut state, &[], true, false, &processes).1, 0);
        assert_eq!(
            pass(&mut state, hosted, false, false, &processes),
            (lead(), 4, 0)
        );
        // A missing lead that may still have a row is not a helper.
        // That leaves the other threads' turns in view.
        assert_eq!(
            pass(&mut state, hosted, false, true, &processes),
            (vec![], 4, 0)
        );
        // A read that fails leaves the last answer, with a note.
        database::fixture(&path)
            .pragma_update(None, "journal_mode", "DELETE")
            .unwrap();
        assert_eq!(
            pass(&mut state, hosted, false, false, &processes),
            (lead(), 4, 1)
        );
        // Until it is too old.
        expire_answer(&mut state);
        assert_eq!(
            pass(&mut state, hosted, false, false, &processes),
            (vec![], 0, 1)
        );
        assert!(state.last.is_none());
        // Or the T3 Code process that hosted its waiting thread is gone.
        database::fixture(&path);
        assert_eq!(
            pass(&mut state, hosted, false, false, &processes),
            (lead(), 4, 0)
        );
        database::fixture(&path)
            .pragma_update(None, "journal_mode", "DELETE")
            .unwrap();
        let restarted = process(10, 0, None, "C:/Programs/T3 Code/T3 Code (Beta).exe");
        let after = [restarted, cli];
        assert_eq!(
            pass(&mut state, hosted, false, false, &after),
            (vec![], 0, 1)
        );
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            pass(&mut state, hosted, false, false, &processes),
            (vec![], 0, 1)
        );
    }
}
