//! Codex's two databases, read through their indexes: the state database with
//! a row for each thread and its spawn edge, and the turn history.

use super::{MAX_HOME_ENTRIES, clean_metadata, project_basename};
use crate::diagnostics::Diagnostics;
use crate::model::{Activity, Agent, TurnFailure, unix_ms};
use crate::providers::database::{self, Unread};
use rusqlite::{Connection, OptionalExtension, Row, types::ValueRef};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

const MAX_SCHEMA_COLUMNS: usize = 128;

/// The activity source of a thread whose state its newest turn's status gives.
pub(crate) const TURN_STATUS: &str =
    "Codex thread_turns latest persisted status (not live token generation)";

/// Why a home has no path of a database.
pub(super) const NOT_FOUND: &str = "none was found";
const NOT_LISTED: &str = "the home's files were not all listed";

/// The newest version of each database, or why there is none to read.
pub(super) struct DatabaseFiles {
    pub(super) state: Result<PathBuf, &'static str>,
    pub(super) history: Result<PathBuf, &'static str>,
}

pub(super) fn discover_databases(home: &Path, diagnostics: &mut Diagnostics) -> DatabaseFiles {
    // A partially enumerated home cannot establish which version is newest.
    let partial = DatabaseFiles {
        state: Err(NOT_LISTED),
        history: Err(NOT_LISTED),
    };
    let Ok(entries) = fs::read_dir(home) else {
        diagnostics.warn(
            "home-unreadable",
            "Codex home cannot be enumerated; session metadata coverage is incomplete.",
        );
        return partial;
    };
    let mut state: Option<(u32, PathBuf)> = None;
    let mut history: Option<(u32, PathBuf)> = None;
    for (count, entry) in entries.enumerate() {
        crate::watch::progress();
        if count >= MAX_HOME_ENTRIES {
            diagnostics.warn(
                "home-cap",
                "Codex home enumeration reached its entry limit; database discovery is incomplete.",
            );
            return partial;
        }
        let Ok(entry) = entry else {
            diagnostics.warn(
                "home-entry",
                "A Codex home entry could not be read; database discovery is incomplete.",
            );
            return partial;
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let (version, newest) = if let Some(version) = database_version(name, "state_") {
            (version, &mut state)
        } else if let Some(version) = database_version(name, "thread_history_") {
            (version, &mut history)
        } else {
            continue;
        };
        let Ok(metadata) = fs::metadata(entry.path()) else {
            diagnostics.warn("database-entry", "A Codex database candidate could not be inspected; latest-version discovery is incomplete.");
            return partial;
        };
        if metadata.is_file() && newest.as_ref().is_none_or(|newest| version > newest.0) {
            *newest = Some((version, entry.path()));
        }
    }
    DatabaseFiles {
        state: state.map(|newest| newest.1).ok_or(NOT_FOUND),
        history: history.map(|newest| newest.1).ok_or(NOT_FOUND),
    }
}

fn database_version(name: &str, prefix: &str) -> Option<u32> {
    let digits = name.strip_prefix(prefix)?.strip_suffix(".sqlite")?;
    if digits.is_empty() || digits.len() > 8 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Every read of a Codex database passes here, so that a test can count the
/// reads of a pass and change a database between them.
fn read<T>(
    path: &Path,
    deadline: Instant,
    query: impl FnMut(&Connection) -> rusqlite::Result<T>,
) -> Result<T, Unread> {
    #[cfg(test)]
    tests::before_read(path);
    database::read(path, deadline, query)
}

/// `query` on the database at `path`, as one moment of it, with the
/// diagnostics of the attempt that gave the answer. `None`, with a
/// diagnostic, when the budget is gone or the database gave no answer.
fn read_database<T>(
    path: &Path,
    deadline: Instant,
    diagnostics: &mut Diagnostics,
    key: &'static str,
    mut query: impl FnMut(&Connection, &mut Diagnostics) -> T,
) -> Option<T> {
    if Instant::now() >= deadline {
        diagnostics.warn("deadline", "Codex metadata collection reached its time budget; remaining live owners have unknown metadata.");
        return None;
    }
    let answer = read(path, deadline, |conn| {
        let mut attempt = diagnostics.clone();
        let value = query(conn, &mut attempt);
        Ok((value, attempt))
    });
    match answer {
        Ok((value, attempt)) => {
            *diagnostics = attempt;
            Some(value)
        }
        Err(Unread::Changing) => {
            diagnostics.warn(key, "A Codex metadata database changed during each read of this pass; affected fields remain unknown until a later pass reads it.");
            None
        }
        Err(Unread::Failed) => {
            diagnostics.warn(
                key,
                "A Codex metadata database could not be read; affected fields remain unknown.",
            );
            None
        }
        Err(Unread::NotWal) => {
            diagnostics.warn(
                key,
                "A Codex metadata database is not in a mode TTAM reads, WAL without a rollback journal; affected fields remain unknown.",
            );
            None
        }
    }
}

/// What the state database holds on each live thread, as far as the budget
/// reached.
pub(super) fn read_state(
    path: &Path,
    ids: &[&str],
    deadline: Instant,
    diagnostics: &mut Diagnostics,
) -> Option<HashMap<String, StateRow>> {
    read_database(
        path,
        deadline,
        diagnostics,
        "state-open",
        |conn, diagnostics| {
            let state = StateDatabase::new(conn, diagnostics);
            let mut rows = HashMap::new();
            for id in ids.iter().take_while(|_| Instant::now() < deadline) {
                let thread = state.thread(id, diagnostics);
                let row = StateRow {
                    thread_read: thread.is_some(),
                    thread: thread.flatten(),
                    edge: state.edge(id, diagnostics),
                };
                rows.insert((*id).to_owned(), row);
            }
            rows
        },
    )
}

/// What the turn history holds on each live thread, as far as the budget
/// reached.
pub(super) fn read_history(
    path: &Path,
    ids: &[&str],
    deadline: Instant,
    diagnostics: &mut Diagnostics,
) -> Option<History> {
    read_database(
        path,
        deadline,
        diagnostics,
        "history-open",
        |conn, diagnostics| {
            let history = HistoryDatabase::new(conn, diagnostics);
            let mut rows = HashMap::new();
            for id in ids.iter().take_while(|_| Instant::now() < deadline) {
                let turn = history.latest_turn(id, diagnostics);
                let row = HistoryRow {
                    turn_read: turn.is_some(),
                    turn: turn.flatten(),
                    item: history.latest_item(id, diagnostics),
                };
                rows.insert((*id).to_owned(), row);
            }
            History {
                path: path.to_path_buf(),
                turn_sql: history.turn_sql,
                rows,
            }
        },
    )
}

#[derive(Default)]
pub(super) struct StateRow {
    pub(super) thread: Option<ThreadMeta>,
    /// The thread lookup answered, so a `None` thread has no row.
    thread_read: bool,
    /// `None` when it is unknown.
    pub(super) edge: Option<Edge>,
}

/// A thread's spawn edge.
pub(super) enum Edge {
    /// It has none: a root.
    Root,
    /// The parent it names, if it names one.
    To(Option<String>),
}

/// Whether the state database or the turn history showed that the thread
/// started a prompt: Codex 0.171.0 writes a thread's row and its turn with
/// the first prompt, and a child thread exists because of one
/// (docs/design.md). Otherwise a line for each on what it showed or why it
/// was not read.
pub(super) fn thread_prompt(
    state: &Result<StateRow, &str>,
    history: &Result<HistoryRow, &str>,
) -> Result<(), Vec<String>> {
    let state = match state {
        Ok(row) if row.thread.is_some() || matches!(row.edge, Some(Edge::To(_))) => {
            return Ok(());
        }
        Ok(row) if row.thread_read && row.edge.is_some() => {
            "state database: shows no thread row or spawn edge".to_owned()
        }
        Ok(_) => "state database: not read (its lookup could not be made)".to_owned(),
        Err(why) => format!("state database: not read ({why})"),
    };
    let history = match history {
        Ok(row) if row.turn.is_some() => return Ok(()),
        Ok(row) if row.turn_read => "turn history: shows no turn".to_owned(),
        Ok(_) => "turn history: not read (its lookup could not be made)".to_owned(),
        Err(why) => format!("turn history: not read ({why})"),
    };
    Err(vec![state, history])
}

/// The turn history of one pass: each live thread's row, and the lookup
/// that reads the threads' latest turns again later in the pass.
pub(super) struct History {
    path: PathBuf,
    turn_sql: Option<String>,
    pub(super) rows: HashMap<String, HistoryRow>,
}

#[derive(Default)]
pub(super) struct HistoryRow {
    pub(super) turn: Option<TurnMeta>,
    /// The turn lookup answered, so a `None` turn has none.
    turn_read: bool,
    pub(super) item: Option<ItemMeta>,
}

impl History {
    /// The latest turn of each of `ids` as the history holds it now, all in
    /// one read. A thread is missing when it has no turn, its lookup failed
    /// or the read gave no answer.
    pub(super) fn latest_turns(
        &self,
        ids: &[&str],
        deadline: Instant,
    ) -> HashMap<String, TurnMeta> {
        let Some(sql) = self.turn_sql.as_deref() else {
            return HashMap::new();
        };
        read(&self.path, deadline, |conn| {
            Ok(ids
                .iter()
                .filter_map(|id| Some(((*id).to_owned(), turn_row(conn, sql, id).ok().flatten()?)))
                .collect())
        })
        .unwrap_or_default()
    }
}

/// Only static, allowlisted table and column identifiers are interpolated into SQL.
fn columns(conn: &Connection, table: &'static str) -> rusqlite::Result<HashSet<String>> {
    let sql = match table {
        "threads" => "PRAGMA table_info('threads')",
        "thread_spawn_edges" => "PRAGMA table_info('thread_spawn_edges')",
        "thread_turns" => "PRAGMA table_info('thread_turns')",
        "thread_items" => "PRAGMA table_info('thread_items')",
        _ => unreachable!("non-allowlisted metadata table"),
    };
    let mut statement = conn.prepare(sql)?;
    let mut rows = statement.query([])?;
    let mut out = HashSet::new();
    while let Some(row) = rows.next()? {
        if out.len() == MAX_SCHEMA_COLUMNS {
            return Err(rusqlite::Error::InvalidQuery);
        }
        out.insert(row.get(1)?);
    }
    Ok(out)
}

/// Refuse any schema/query shape requiring table scans or a temporary sort.
fn indexed(conn: &Connection, sql: &str) -> bool {
    let result = (|| -> rusqlite::Result<bool> {
        let mut statement = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        let mut rows = statement.query(["__metadata_probe__"])?;
        let mut search = false;
        let mut count = 0;
        while let Some(row) = rows.next()? {
            count += 1;
            if count > 16 {
                return Ok(false);
            }
            let plan: String = row.get(3)?;
            if plan.contains("SCAN ") || plan.contains("TEMP B-TREE") {
                return Ok(false);
            }
            search |= plan.contains("SEARCH ");
        }
        Ok(search)
    })();
    result.unwrap_or(false)
}

fn text_expr(columns: &HashSet<String>, column: &'static str, max: usize) -> String {
    if columns.contains(column) {
        format!("CASE WHEN typeof({column})='text' THEN substr({column},1,{max}) END")
    } else {
        "NULL".into()
    }
}

fn integer_expr(columns: &HashSet<String>, column: &'static str) -> String {
    if columns.contains(column) {
        format!("CASE WHEN typeof({column})='integer' THEN {column} END")
    } else {
        "NULL".into()
    }
}

struct StateDatabase<'a> {
    conn: &'a Connection,
    thread_sql: Option<String>,
    parent_sql: Option<String>,
}

impl<'a> StateDatabase<'a> {
    fn new(conn: &'a Connection, diagnostics: &mut Diagnostics) -> Self {
        const TEXT: &[(&str, usize)] = &[
            ("cwd", 4096),
            ("source", 256),
            ("agent_path", 1024),
            ("agent_nickname", 128),
            ("agent_role", 128),
            ("model", 128),
            ("model_provider", 128),
            ("reasoning_effort", 64),
            ("cli_version", 64),
            ("history_mode", 64),
            ("rollout_path", 4096),
            ("name", 128),
            ("title", 128),
            ("agent_type", 128),
            ("originator", 128),
        ];
        let thread_columns = columns(conn, "threads").unwrap_or_default();
        let thread_sql = if thread_columns.contains("id") {
            let mut expressions: Vec<_> = TEXT
                .iter()
                .map(|&(name, max)| text_expr(&thread_columns, name, max))
                .collect();
            expressions.push(integer_expr(&thread_columns, "tokens_used"));
            expressions.push(integer_expr(&thread_columns, "updated_at_ms"));
            let sql = format!(
                "SELECT {} FROM threads WHERE id=?1 LIMIT 1",
                expressions.join(",")
            );
            if TEXT.iter().any(|(name, _)| {
                !matches!(*name, "name" | "title" | "agent_type" | "originator")
                    && !thread_columns.contains(*name)
            }) || !thread_columns.contains("tokens_used")
                || !thread_columns.contains("updated_at_ms")
            {
                diagnostics.info("thread-columns", "Codex thread schema omits some supported metadata columns; those fields remain unknown.");
            }
            indexed(conn, &sql).then_some(sql)
        } else {
            None
        };
        if thread_sql.is_none() {
            diagnostics.warn("thread-schema", "Codex threads schema has no usable indexed identity lookup; thread metadata was skipped.");
        }
        let edges = columns(conn, "thread_spawn_edges").unwrap_or_default();
        let parent_sql = if edges.contains("child_thread_id") && edges.contains("parent_thread_id")
        {
            let sql = format!(
                "SELECT {} FROM thread_spawn_edges WHERE child_thread_id=?1 LIMIT 1",
                text_expr(&edges, "parent_thread_id", 128)
            );
            indexed(conn, &sql).then_some(sql)
        } else {
            None
        };
        if parent_sql.is_none() {
            diagnostics.info(
                "edge-schema",
                "Codex parent metadata is unavailable through an indexed child lookup.",
            );
        }
        Self {
            conn,
            thread_sql,
            parent_sql,
        }
    }

    /// The thread's row: `None` when the lookup is unavailable or failed.
    fn thread(&self, id: &str, diagnostics: &mut Diagnostics) -> Option<Option<ThreadMeta>> {
        let sql = self.thread_sql.as_ref()?;
        match self
            .conn
            .query_row(sql, [id], |row| {
                Ok(ThreadMeta {
                    cwd: row.get(0)?,
                    source: row.get(1)?,
                    _agent_path: row.get(2)?,
                    nickname: row.get(3)?,
                    role: row.get(4)?,
                    model: row.get(5)?,
                    provider: row.get(6)?,
                    effort: row.get(7)?,
                    cli_version: row.get(8)?,
                    history_mode: row.get(9)?,
                    rollout_path: row.get(10)?,
                    name: row.get(11)?,
                    title: row.get(12)?,
                    agent_type: row.get(13)?,
                    originator: row.get(14)?,
                    tokens: nonnegative(row.get(15)?),
                    updated_ms: nonnegative(row.get(16)?),
                })
            })
            .optional()
        {
            Ok(meta) => Some(meta),
            Err(_) => {
                diagnostics.warn(
                    "thread-query",
                    "Codex thread metadata could not be read within its schema/time limits.",
                );
                None
            }
        }
    }

    /// The thread's spawn edge: `None` when the lookup is unavailable or
    /// failed.
    fn edge(&self, id: &str, diagnostics: &mut Diagnostics) -> Option<Edge> {
        let sql = self.parent_sql.as_ref()?;
        match self
            .conn
            .query_row(sql, [id], |row| row.get::<_, Option<String>>(0))
            .optional()
        {
            Ok(edge) => Some(edge.map_or(Edge::Root, Edge::To)),
            Err(_) => {
                diagnostics.warn(
                    "parent-query",
                    "Codex parent metadata could not be read within its schema/time limits.",
                );
                None
            }
        }
    }
}

/// Whether a thread source names a subagent, in any spelling.
fn names_subagent(source: &str) -> bool {
    let source = source.to_ascii_lowercase();
    source.contains("subagent") || source.contains("spawn")
}

/// Whether a thread source is affirmative evidence of a root session: it is
/// set and does not name a subagent. An absent or empty source is not.
pub(super) fn is_root_source(source: Option<&str>) -> bool {
    source.is_some_and(|source| !source.trim().is_empty() && !names_subagent(source))
}

fn nonnegative(value: Option<i64>) -> Option<u64> {
    value.and_then(|n| n.try_into().ok())
}

pub(super) struct ThreadMeta {
    cwd: Option<String>,
    pub(super) source: Option<String>,
    _agent_path: Option<String>,
    nickname: Option<String>,
    role: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    effort: Option<String>,
    cli_version: Option<String>,
    history_mode: Option<String>,
    pub(super) rollout_path: Option<String>,
    name: Option<String>,
    title: Option<String>,
    agent_type: Option<String>,
    originator: Option<String>,
    tokens: Option<u64>,
    updated_ms: Option<u64>,
}

/// A Codex thread's surface and the evidence that named it, from the
/// thread's `originator` and `source` as one record (`from`) holds them.
///
/// The originator is the client name the thread was started under: the
/// app-server takes it from its client, so a T3 Code thread says `T3 Code`.
/// The source alone cannot name the client: the app-server writes `vscode`
/// for every client, so that value is shown as `app-server`. A source that
/// names a subagent is no surface. Without either value the surface stays
/// unknown.
fn codex_surface(
    originator: Option<&str>,
    source: Option<&str>,
    from: &str,
) -> Option<(String, String)> {
    if let Some(raw) = originator
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| clean_metadata(s.to_owned(), 64))
    {
        let key: String = raw
            .to_ascii_lowercase()
            .chars()
            .map(|c| if c == ' ' || c == '_' { '-' } else { c })
            .collect();
        let surface = match key.as_str() {
            "t3-code" | "t3code" => "t3-code".to_owned(),
            "codex-exec" => "exec".to_owned(),
            "codex-tui" | "codex-cli-rs" | "codex-cli" => "cli".to_owned(),
            "codex-vscode" => "vscode".to_owned(),
            "codex-desktop" => "codex-desktop".to_owned(),
            _ => raw.clone(),
        };
        return Some((surface, format!("Codex {from} originator {raw:?}")));
    }
    let raw = source
        .map(str::trim)
        .filter(|s| !s.is_empty() && !names_subagent(s) && !s.starts_with('{'))
        .and_then(|s| clean_metadata(s.to_owned(), 64))?;
    if raw.eq_ignore_ascii_case("vscode") {
        return Some((
            "app-server".into(),
            format!(
                "Codex {from} source {raw:?}, which the app-server writes for every client; no originator"
            ),
        ));
    }
    let source = format!("Codex {from} source {raw:?}; no originator");
    Some((raw, source))
}

impl ThreadMeta {
    pub(super) fn apply(self, agent: &mut Agent) {
        agent.project = self
            .cwd
            .filter(|s| !s.is_empty())
            .map(|s| crate::wire::strip_verbatim(&s))
            .or(agent.project.take());
        (agent.surface, agent.surface_source) = codex_surface(
            self.originator.as_deref(),
            self.source.as_deref(),
            "thread row",
        )
        .unzip();
        if let Some(name) = [self.name, self.title, self.nickname]
            .into_iter()
            .flatten()
            .find_map(|s| clean_metadata(s, 128))
            .or_else(|| agent.project.as_deref().and_then(project_basename))
        {
            agent.name = name;
        }
        agent.version = self.cli_version.and_then(|s| clean_metadata(s, 64));
        agent.agent_type = self
            .agent_type
            .and_then(|s| clean_metadata(s, 128))
            .or_else(|| self.role.clone().and_then(|s| clean_metadata(s, 128)));
        agent.model = self.model.filter(|s| !s.is_empty());
        agent.effort = self.effort.filter(|s| !s.is_empty());
        for (label, value) in [
            ("Role", self.role),
            ("Model provider", self.provider),
            ("History mode", self.history_mode),
        ] {
            if let Some(value) = value.filter(|s| !s.is_empty()) {
                agent.notes.push(format!("{label}: {value}"));
            }
        }
        agent.usage.stored_total_tokens = self.tokens;
        agent.usage.observed_at_ms = self.updated_ms;
        if self.tokens.is_some() {
            agent.usage.source = Some(
                "Codex threads.tokens_used stored cumulative snapshot; current context unknown"
                    .into(),
            );
        }
    }
}

struct HistoryDatabase<'a> {
    conn: &'a Connection,
    turn_sql: Option<String>,
    item_sql: Option<String>,
}

impl<'a> HistoryDatabase<'a> {
    fn new(conn: &'a Connection, diagnostics: &mut Diagnostics) -> Self {
        let available = columns(conn, "thread_turns").unwrap_or_default();
        let turn_sql = if ["thread_id", "rollout_ordinal", "status"]
            .iter()
            .all(|name| available.contains(*name))
        {
            // Native started_at/completed_at integers are Unix seconds, unlike
            // the explicitly named *_ms thread/item columns.
            let time = |name: &'static str| {
                if available.contains(name) {
                    format!(
                        "CASE WHEN typeof({name})='text' THEN substr({name},1,64) WHEN typeof({name})='integer' THEN {name} END"
                    )
                } else {
                    "NULL".into()
                }
            };
            // Only the kind of the error: its message can hold content.
            let error = if available.contains("error_json") {
                "CASE WHEN json_valid(error_json) THEN substr(error_json -> '$.codexErrorInfo',1,256) END"
            } else {
                "NULL"
            };
            let sql = format!(
                "SELECT {},{},{},{},{},{error} FROM thread_turns WHERE thread_id=?1 ORDER BY rollout_ordinal DESC LIMIT 1",
                text_expr(&available, "status", 64),
                time("started_at"),
                time("completed_at"),
                text_expr(&available, "root_turn_id", 128),
                text_expr(&available, "turn_id", 128)
            );
            if ["started_at", "completed_at", "root_turn_id"]
                .iter()
                .any(|name| !available.contains(*name))
            {
                diagnostics.info(
                    "turn-columns",
                    "Codex turn schema omits some supported timestamps or root-turn metadata.",
                );
            }
            indexed(conn, &sql).then_some(sql)
        } else {
            None
        };
        if turn_sql.is_none() {
            diagnostics.warn("turn-schema", "Codex latest-turn schema has no supported indexed lookup; activity remains unknown.");
        }
        let items = columns(conn, "thread_items").unwrap_or_default();
        // Inspected native 0.167 schema (2026-11-11): thread_turns has
        // status/start/end, thread_items has type/start/end and item_json. Neither
        // exposes token counters or a pending-approval state. Never fetch
        // content-bearing item_json or infer waiting from an old tool type.
        if !["context_tokens", "model_context_window", "last_token_usage"]
            .iter()
            .any(|name| available.contains(*name) || items.contains(*name))
        {
            diagnostics.info("native-token-columns", "Codex native turn/item tables expose no supported context token columns; only freshness-checked rollout telemetry can supply context.");
        }
        diagnostics.info("native-approval-coverage", "Codex native turn/item metadata has no supported pending-approval field; persisted inProgress does not distinguish working from approval waits.");
        let item_sql = if ["thread_id", "item_type", "updated_at_ordinal"]
            .iter()
            .all(|name| items.contains(*name))
        {
            let sql = format!(
                "SELECT {},{},{} FROM thread_items WHERE thread_id=?1 ORDER BY updated_at_ordinal DESC LIMIT 1",
                text_expr(&items, "item_type", 64),
                integer_expr(&items, "started_at_ms"),
                integer_expr(&items, "completed_at_ms")
            );
            indexed(conn, &sql).then_some(sql)
        } else {
            None
        };
        if item_sql.is_none() {
            diagnostics.info("item-schema", "Codex typed-item metadata has no supported indexed lookup; tool class remains unknown.");
        }
        Self {
            conn,
            turn_sql,
            item_sql,
        }
    }

    /// The thread's latest turn: `None` when the lookup is unavailable or
    /// failed.
    fn latest_turn(&self, id: &str, diagnostics: &mut Diagnostics) -> Option<Option<TurnMeta>> {
        let sql = self.turn_sql.as_ref()?;
        match turn_row(self.conn, sql, id) {
            Ok(turn) => {
                if turn.is_none() {
                    diagnostics.info("turn-missing", "Some live Codex owners have no persisted turn state; their activity remains unknown.");
                }
                Some(turn)
            }
            Err(_) => {
                diagnostics.warn(
                    "turn-query",
                    "Codex latest-turn state could not be read within its schema/time limits.",
                );
                None
            }
        }
    }

    fn latest_item(&self, id: &str, diagnostics: &mut Diagnostics) -> Option<ItemMeta> {
        let sql = self.item_sql.as_ref()?;
        let item = self
            .conn
            .query_row(sql, [id], |row| {
                Ok(ItemMeta {
                    kind: row.get(0)?,
                    started: nonnegative(row.get(1)?),
                    completed: nonnegative(row.get(2)?),
                })
            })
            .optional();
        match item {
            Ok(item) => item,
            Err(_) => {
                diagnostics.info(
                    "item-query",
                    "Codex typed-item metadata could not be read within its schema/time limits.",
                );
                None
            }
        }
    }
}

/// A thread's latest turn by the lookup `sql` that [`HistoryDatabase`]
/// built.
fn turn_row(conn: &Connection, sql: &str, id: &str) -> rusqlite::Result<Option<TurnMeta>> {
    conn.query_row(sql, [id], |row| {
        Ok(TurnMeta {
            status: row.get(0)?,
            started: sql_timestamp(row, 1)?,
            completed: sql_timestamp(row, 2)?,
            _root_turn: row.get(3)?,
            turn_id: row.get(4)?,
            error: row.get(5)?,
        })
    })
    .optional()
}

/// A thread's latest typed item.
pub(super) struct ItemMeta {
    kind: Option<String>,
    started: Option<u64>,
    completed: Option<u64>,
}

impl ItemMeta {
    pub(super) fn apply(self, agent: &mut Agent) {
        // Item type is metadata only. Never fetch item_json, including
        // tool arguments, output, messages or approval/error payloads.
        agent.last_tool = match self.kind.as_deref() {
            Some(
                "commandExecution"
                | "fileChange"
                | "mcpToolCall"
                | "dynamicToolCall"
                | "webSearch"
                | "imageView"
                | "collabAgentToolCall",
            ) => self.kind,
            _ => None,
        };
        if let Some(at) = self.completed.or(self.started) {
            agent.last_activity_ms = Some(
                agent
                    .last_activity_ms
                    .map_or(at, |previous| previous.max(at)),
            );
        }
    }
}

/// The kind of an error as `codexErrorInfo` tells it: a name, or a name with
/// the status of the provider's answer.
fn failure(error: Option<&str>) -> TurnFailure {
    #[derive(serde::Deserialize)]
    struct Answer {
        #[serde(rename = "httpStatusCode")]
        status: Option<u16>,
    }
    let Some(error) = error else {
        return TurnFailure::Other;
    };
    match serde_json::from_str::<&str>(error) {
        Ok(
            "usageLimitExceeded"
            | "apiKeySpendLimitExceeded"
            | "projectSpendLimitExceeded"
            | "organizationSpendLimitExceeded"
            | "gatewaySpendLimitExceeded",
        ) => TurnFailure::UsageLimit,
        Ok("rateLimitExceeded") => TurnFailure::RateLimit,
        Ok("internalServerError" | "serverOverloaded") => TurnFailure::ServerError,
        Ok("unauthorized") => TurnFailure::SignIn,
        Ok(_) => TurnFailure::Other,
        Err(_) => serde_json::from_str::<HashMap<String, Answer>>(error)
            .ok()
            .filter(|named| named.len() == 1)
            .and_then(|named| named.into_values().next()?.status)
            .map_or(TurnFailure::Other, TurnFailure::of_status),
    }
}

pub(super) struct TurnMeta {
    pub(super) turn_id: Option<String>,
    status: Option<String>,
    pub(super) started: Option<u64>,
    completed: Option<u64>,
    _root_turn: Option<String>,
    error: Option<String>,
}

impl TurnMeta {
    pub(super) fn apply(&self, agent: &mut Agent, diagnostics: &mut Diagnostics) {
        (agent.activity, agent.activity_since_ms) = match self.status.as_deref() {
            Some("inProgress") => (Activity::Working, self.started),
            Some("completed" | "interrupted") => (Activity::Idle, self.completed),
            Some("failed") => {
                agent.failure = Some(failure(self.error.as_deref()));
                agent.error_id = self.turn_id.clone();
                (Activity::Failed, self.completed)
            }
            _ => {
                diagnostics.info(
                    "turn-status",
                    "An unrecognized Codex turn status was preserved as unknown activity.",
                );
                (Activity::Unknown, None)
            }
        };
        agent.activity_source = TURN_STATUS.into();
        agent.last_activity_ms = self.completed.or(self.started);
    }
}

fn sql_timestamp(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<u64>> {
    Ok(match row.get_ref(index)? {
        ValueRef::Integer(value) if value >= 0 => (value as u64).checked_mul(1000),
        ValueRef::Text(value) => std::str::from_utf8(value).ok().and_then(unix_ms),
        _ => None,
    })
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "the tests write the provider's databases"
)]
mod tests;
