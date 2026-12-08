//! Time Codex collection passes over a synthetic home.
//!
//! ```text
//! cargo run --release --example codex_pass -- DIR THREADS WAL_MIB [PASSES]
//! ```
//!
//! Builds a Codex home of invented data in a new folder under DIR: a state
//! database, a history database whose `-wal` holds about WAL_MIB MiB of valid
//! frames, and THREADS native threads, each with a rollout whose reading is
//! current, all owned by one synthetic process. Then runs PASSES passes
//! (default 25) after five unmeasured ones, with one collector as the live
//! view keeps it, and prints the median and spread of a pass and how many rows
//! had their context. The history's writer stays open and idle during the
//! passes, and the run fails if any of the home's databases changed during
//! them. The folder is removed at the end.

#![allow(
    clippy::disallowed_methods,
    reason = "writes the synthetic provider databases"
)]

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, params};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};
use ttam_core::model::{Home, ProcessInfo, ProcessKey, SessionOwner};
use ttam_core::providers::codex::CodexCollector;

/// 2026-11-11T06:20:00Z, an invented turn start. Every reading follows it.
const STARTED: i64 = 1_794_378_000;
const WARM_UP: usize = 5;
/// More than any provider's log the reader takes: it stops at 64 MiB.
const MAX_WAL_MIB: f64 = 256.0;

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [dir, threads, wal_mib, rest @ ..] = &args[..] else {
        bail!("usage: codex_pass DIR THREADS WAL_MIB [PASSES]");
    };
    let threads: usize = threads.parse().context("THREADS")?;
    if threads == 0 {
        bail!("THREADS must be at least 1");
    }
    let wal_mib: f64 = wal_mib.parse().context("WAL_MIB")?;
    // The log is written until it holds this much: a size with no end would
    // fill the volume.
    if !wal_mib.is_finite() || !(0.0..=MAX_WAL_MIB).contains(&wal_mib) {
        bail!("WAL_MIB must be between 0 and {MAX_WAL_MIB}");
    }
    let passes: usize = match rest.first() {
        Some(p) => p.parse().context("PASSES")?,
        None => 25,
    };
    if passes == 0 {
        bail!("PASSES must be at least 1");
    }
    let temp = tempfile::TempDir::new_in(dir).context("a folder for the home")?;
    let home = Home {
        label: "synthetic".into(),
        path: temp.path().into(),
        origin: ttam_core::model::Origin::Named,
    };
    let ids: Vec<String> = (0..threads)
        .map(|i| format!("019a0000-0000-7000-8000-{i:012x}"))
        .collect();
    write_state(&home.path, &ids)?;
    // Kept open so that its log is neither checkpointed nor removed.
    let history = write_history(&home.path, &ids, wal_mib)?;

    let process = ProcessInfo {
        key: ProcessKey {
            pid: 4242,
            started: 123_456,
        },
        parent_pid: None,
        launcher: None,
        executable: "synthetic-codex".into(),
        args: vec![],
        cwd: None,
        started_at_ms: 1_794_377_000_000,
        start_uncertainty_ms: 0,
        cpu_percent: None,
        rss_bytes: 0,
        suspended: false,
        provider_home: None,
    };
    let owners: Vec<SessionOwner> = ids
        .iter()
        .map(|id| SessionOwner {
            session_id: id.clone(),
            owner: process.key,
            evidence: "synthetic exact writer ownership".into(),
            rollout_path: None,
        })
        .collect();

    // Files just written cost more to open; let them settle first.
    std::thread::sleep(Duration::from_secs(2));
    let before = stamps(&home.path)?;
    let mut collector = CodexCollector::new();
    let mut times = Vec::with_capacity(passes);
    let mut context_rows = Vec::with_capacity(passes);
    let mut incomplete = 0;
    for pass in 0..WARM_UP + passes {
        let start = Instant::now();
        let result = collector.collect(&home, std::slice::from_ref(&process), &owners);
        let elapsed = start.elapsed();
        if result.agents.len() != threads {
            bail!("{} rows for {threads} threads", result.agents.len());
        }
        if pass < WARM_UP {
            continue;
        }
        times.push(elapsed.as_secs_f64() * 1000.0);
        context_rows.push(
            result
                .agents
                .iter()
                .filter(|a| a.usage.context_tokens.is_some())
                .count(),
        );
        incomplete += usize::from(result.incomplete);
    }
    if stamps(&home.path)? != before {
        bail!("a database of the home changed during the passes");
    }
    drop(history);

    times.sort_by(f64::total_cmp);
    let at = |q: f64| times[((times.len() - 1) as f64 * q).round() as usize];
    let wal = before
        .iter()
        .find(|(name, ..)| name == "thread_history_1.sqlite-wal")
        .map_or(0, |(_, len, _)| *len);
    println!(
        "threads={threads} wal_mib={:.2} passes={passes} median_ms={:.2} min_ms={:.2} p10_ms={:.2} p90_ms={:.2} max_ms={:.2} context_rows_min={} context_rows_max={} incomplete={incomplete}",
        wal as f64 / 1_048_576.0,
        at(0.5),
        at(0.0),
        at(0.1),
        at(0.9),
        at(1.0),
        context_rows.iter().min().unwrap_or(&0),
        context_rows.iter().max().unwrap_or(&0),
    );
    Ok(())
}

fn write_state(home: &Path, ids: &[String]) -> Result<()> {
    let state = Connection::open(home.join("state_5.sqlite"))?;
    state.execute_batch(
        "PRAGMA journal_mode=WAL;
        CREATE TABLE threads (
            id TEXT PRIMARY KEY, cwd TEXT, source TEXT, agent_path TEXT,
            agent_nickname TEXT, agent_role TEXT, model TEXT, model_provider TEXT,
            reasoning_effort TEXT, cli_version TEXT, history_mode TEXT, tokens_used INTEGER,
            updated_at_ms INTEGER, rollout_path TEXT, title TEXT
        );
        CREATE TABLE thread_spawn_edges (
            child_thread_id TEXT PRIMARY KEY, parent_thread_id TEXT, status TEXT
        );",
    )?;
    for (index, id) in ids.iter().enumerate() {
        let rollout = home.join(format!("{id}.jsonl"));
        fs::write(
            &rollout,
            format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"session_id\":\"{id}\",\"history_mode\":\"paginated\"}}}}\n\
                 {{\"timestamp\":\"2026-11-11T06:20:10Z\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"last_token_usage\":{{\"total_tokens\":{}}},\"total_token_usage\":{{\"total_tokens\":999999,\"output_tokens\":10}},\"model_context_window\":200000}}}}}}\n",
                1000 + index
            ),
        )?;
        state.execute(
            "INSERT INTO threads (id,cwd,source,model,cli_version,history_mode,tokens_used,updated_at_ms,rollout_path,title)
             VALUES (?1,'/synthetic/project','appServer','synthetic-model','0.0.0','paginated',1000,1794378000000,?2,'Synthetic thread')",
            params![id, rollout.to_str().context("a rollout path in UTF-8")?],
        )?;
    }
    Ok(())
}

/// The history database, its writer left open with about `wal_mib` MiB of
/// commits in its log.
fn write_history(home: &Path, ids: &[String], wal_mib: f64) -> Result<Connection> {
    let history = Connection::open(home.join("thread_history_1.sqlite"))?;
    history.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
        CREATE TABLE thread_turns (
            thread_id TEXT, turn_id TEXT, rollout_ordinal INTEGER, status TEXT,
            started_at INTEGER, completed_at INTEGER, root_turn_id TEXT,
            PRIMARY KEY(thread_id,turn_id)
        );
        CREATE INDEX idx_thread_turns_page ON thread_turns(thread_id,rollout_ordinal);
        CREATE TABLE thread_items (
            thread_id TEXT, turn_id TEXT, item_id TEXT, rollout_ordinal INTEGER,
            item_type TEXT, updated_at_ordinal INTEGER, started_at_ms INTEGER,
            completed_at_ms INTEGER, item_json TEXT,
            PRIMARY KEY(thread_id,turn_id,item_id)
        );
        CREATE INDEX idx_thread_items_updated_page ON thread_items(thread_id,updated_at_ordinal);",
    )?;
    for id in ids {
        history.execute(
            "INSERT INTO thread_turns VALUES (?1,'turn-1',1,'completed',?2,?3,'turn-1')",
            params![id, STARTED, STARTED + 600],
        )?;
    }
    let wal = home.join("thread_history_1.sqlite-wal");
    let filler = "synthetic item ".repeat(200);
    let mut item = 0_i64;
    while (fs::metadata(&wal)?.len() as f64) < wal_mib * 1_048_576.0 {
        let commit = history.unchecked_transaction()?;
        for _ in 0..8 {
            commit.execute(
                "INSERT INTO thread_items VALUES (?1,'turn-1',?2,1,'agentMessage',?3,NULL,NULL,?4)",
                params![
                    ids[item as usize % ids.len()],
                    format!("item-{item}"),
                    item,
                    filler
                ],
            )?;
            item += 1;
        }
        commit.commit()?;
    }
    Ok(history)
}

/// Each file of the home's databases: name, length and write time.
fn stamps(home: &Path) -> Result<Vec<(String, u64, SystemTime)>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(home)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.contains(".sqlite") {
            let metadata = entry.metadata()?;
            out.push((name, metadata.len(), metadata.modified()?));
        }
    }
    out.sort();
    Ok(out)
}
