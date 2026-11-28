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
}

/// A thread whose provider process is gone while delegates it started run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Waiting {
    pub thread: Thread,
    /// The T3 Code process that runs the delegates' processes.
    pub host: ProcessKey,
    /// How many of its delegates have a row.
    pub delegates: usize,
}

/// A turn under way in an open thread, and the open thread that started it
/// as a delegate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Turn {
    pub thread: Thread,
    pub lead: Option<Thread>,
}

/// The surface of a row that T3 Code hosts.
const SURFACE: &str = "t3-code";

/// How long one pass may spend on T3 Code's database.
const BUDGET: Duration = Duration::from_millis(500);

/// What the latest read of T3 Code's state answered, which stands while a
/// read fails: T3 Code writes so often that a read can see a change twice.
#[derive(Default)]
pub(crate) struct T3Code {
    turns: Option<Vec<Turn>>,
}

impl T3Code {
    /// The paused threads of this pass; `held` are the threads whose rows
    /// the pass cannot tell about. T3 Code's database is read only while a
    /// row that T3 Code hosts is live: a waiting thread needs a delegate
    /// that has a row.
    pub(crate) fn paused(
        &mut self,
        user_home: Option<&Path>,
        agents: &[Agent],
        held: &HashSet<Thread>,
        processes: &[ProcessInfo],
        diagnostics: &mut Vec<Diagnostic>,
    ) -> Paused {
        let hosted = agents.iter().any(|a| a.surface.as_deref() == Some(SURFACE));
        let Some(path) = user_home.map(database_path).filter(|_| hosted) else {
            self.turns = None;
            return Paused::default();
        };
        let read = crate::watch::reading(crate::watch::Subject::File(&path), || {
            if !path.is_file() {
                return Err(None);
            }
            turns(&path, Instant::now() + BUDGET).map_err(Some)
        });
        let note = match read {
            Ok(turns) => {
                self.turns = Some(turns);
                None
            }
            Err(None) => {
                self.turns = None;
                Some(
                    "T3 Code's thread state was not found in its default folder, so a thread whose process T3 Code ends while it waits for its delegates ends its row.",
                )
            }
            Err(Some(why)) => Some(match why {
                Unread::Failed => {
                    "T3 Code's thread state could not be read; its last answer stands."
                }
                Unread::Changing => {
                    "T3 Code's thread state changed during each read; its last answer stands."
                }
                Unread::NotWal => {
                    "T3 Code's thread state is not in WAL mode; its last answer stands."
                }
            }),
        };
        diagnostics.extend(note.map(|note| Diagnostic::info("t3 code", note)));
        let Some(turns) = &self.turns else {
            return Paused::default();
        };
        let (paused, unhosted) = decide(turns, agents, held, processes);
        if unhosted {
            diagnostics.push(Diagnostic::info(
                "t3 code",
                "A T3 Code thread waits for its delegates, but the T3 Code process that runs them was not found, so its row ends.",
            ));
        }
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

/// The threads with no row of their own, also none `held`, that wait, each
/// for its delegates whose turn is under way and that have a row, on the
/// T3 Code process that runs them, and those whose own turn is under way.
/// Also whether a waiting thread was found without that T3 Code process.
pub(crate) fn decide(
    turns: &[Turn],
    agents: &[Agent],
    held: &HashSet<Thread>,
    processes: &[ProcessInfo],
) -> (Paused, bool) {
    let rows: HashMap<(Provider, &str), ProcessKey> = agents
        .iter()
        .filter(|a| a.kind == RowKind::Session)
        .map(|a| {
            let id = (a.conversation.provider, a.conversation.session_id.as_str());
            (id, a.owner)
        })
        .collect();
    let row = |(provider, id): &Thread| rows.get(&(*provider, id.as_str())).copied();
    let unseen = |thread: &Thread| row(thread).is_none() && !held.contains(thread);
    let mut leads: HashMap<&Thread, HashMap<&Thread, ProcessKey>> = HashMap::new();
    for turn in turns {
        if let Some(lead) = &turn.lead
            && let Some(owner) = row(&turn.thread)
            && unseen(lead)
        {
            leads.entry(lead).or_default().insert(&turn.thread, owner);
        }
    }
    // T3 Code starts some providers through a shell that the scan does not
    // read, such as Codex's app server through `cmd.exe` (docs/design.md),
    // so a delegate of those reaches no T3 Code process. The one that the
    // other rows T3 Code hosts reach is then the host.
    let hosts: HashSet<ProcessKey> = agents
        .iter()
        .filter(|a| a.surface.as_deref() == Some(SURFACE))
        .filter_map(|a| host_of(a.owner, processes))
        .collect();
    let only = (hosts.len() == 1)
        .then(|| hosts.iter().next().copied())
        .flatten();
    let mut unhosted = false;
    let mut waiting: Vec<_> = leads
        .into_iter()
        .filter_map(|(thread, delegates)| {
            let host = delegates
                .values()
                .find_map(|owner| host_of(*owner, processes))
                .or(only);
            unhosted |= host.is_none();
            Some(Waiting {
                thread: thread.clone(),
                host: host?,
                delegates: delegates.len(),
            })
        })
        .collect();
    waiting.sort_by(|a, b| a.thread.1.cmp(&b.thread.1));
    let resuming = turns
        .iter()
        .filter(|turn| unseen(&turn.thread))
        .map(|turn| turn.thread.clone())
        .collect();
    (Paused { waiting, resuming }, unhosted)
}

/// The T3 Code process among `owner`'s ancestors in the pass, up to a
/// launcher between them. A parent PID names the parent only when the
/// process that holds it was created before its child.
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
mod tests {
    use super::*;
    use crate::model::Conversation;

    /// A T3 Code database with only the tables and columns the read uses,
    /// and invented threads.
    fn database(dir: &Path) -> PathBuf {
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

    fn process(pid: u32, started: u64, parent: Option<u32>, executable: &str) -> ProcessInfo {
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
            ..crate::kill::tests::row(session, session, owner.pid, None, RowKind::Session)
        }
    }

    #[test]
    fn a_thread_waits_while_it_has_no_row_and_a_delegate_with_a_row_runs() {
        let t3 = process(10, 1, None, "C:/Programs/t3code/T3 Code (Beta).exe");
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
                agents,
                &HashSet::new(),
                processes,
            );
            (paused.waiting, unhosted)
        };
        let expected = Waiting {
            thread: lead,
            host: t3.key,
            delegates: 1,
        };
        let alone = std::slice::from_ref(&delegate);
        assert_eq!(waiting(alone, &processes), (vec![expected], false));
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
        let later = process(10, 5, None, "C:/Programs/t3code/T3 Code (Beta).exe");
        assert_eq!(waiting(alone, &[later, cli.clone()]), (vec![], true));
        // A delegate behind a shell the scan does not read is on the one
        // T3 Code process that another row T3 Code hosts reaches.
        let behind = process(40, 4, Some(30), "C:/bin/codex.exe");
        let delegate = row("delegate", behind.key);
        let other = Agent {
            surface: Some(SURFACE.into()),
            ..row("other", cli.key)
        };
        let processes = [t3.clone(), cli, behind];
        let found = waiting(&[delegate.clone(), other], &processes);
        assert_eq!(found.0.iter().map(|w| w.host).collect::<Vec<_>>(), [t3.key]);
        assert_eq!(waiting(&[delegate], &processes), (vec![], true));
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
        let (paused, _) = decide(&turns, &[running], &HashSet::new(), &[]);
        assert_eq!(
            paused.resuming,
            HashSet::from([thread(Provider::Claude, "starting")])
        );
    }

    #[test]
    fn the_state_is_read_while_t3_code_hosts_a_row_and_its_last_answer_stands() {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join(".t3").join("userdata");
        std::fs::create_dir_all(&folder).unwrap();
        let path = database(&folder);
        let t3 = process(10, 1, None, "C:/Programs/t3code/T3 Code (Beta).exe");
        let cli = process(20, 2, Some(10), "C:/bin/claude.exe");
        let delegate = row("claude-session", cli.key);
        let hosted = Agent {
            surface: Some(SURFACE.into()),
            ..delegate.clone()
        };
        let processes = [t3.clone(), cli];
        let mut state = T3Code::default();
        let mut pass = |agents: &[Agent]| {
            let mut diagnostics = Vec::new();
            let paused = state.paused(
                Some(home.path()),
                agents,
                &HashSet::new(),
                &processes,
                &mut diagnostics,
            );
            let leads: Vec<_> = paused.waiting.into_iter().map(|w| w.thread.1).collect();
            (leads, diagnostics.len())
        };
        let lead = || vec![String::from("lead-session")];
        // No row that T3 Code hosts: nothing is read.
        assert_eq!(pass(std::slice::from_ref(&delegate)), (vec![], 0));
        assert_eq!(pass(std::slice::from_ref(&hosted)), (lead(), 0));
        // A read that fails leaves the last answer, with a note.
        database::fixture(&path)
            .pragma_update(None, "journal_mode", "DELETE")
            .unwrap();
        assert_eq!(pass(std::slice::from_ref(&hosted)), (lead(), 1));
        std::fs::remove_file(&path).unwrap();
        assert_eq!(pass(std::slice::from_ref(&hosted)), (vec![], 1));
    }
}
