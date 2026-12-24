use super::super::processes::{WAITING, WRITER};
use super::super::{
    AGY, CLAUDE_ACCOUNT, CLAUDE_FIVE_HOURS, CLAUDE_ORGANIZATION, CLAUDE_TOKEN, CURSOR_CHAT,
    GROK_SESSION, HOUR, MIN, Machine, SESSION, THREADS, antigravity_sign_in, append, cursor_store,
    iso, statusline, touch, turn_id, write,
};
use super::{Call, Step, Turn};
use crate::providers::{cursor::fixture as cursor_files, grok::fixture as grok_files};
use rusqlite::params;
use serde_json::json;
use std::fs;

/// The session of a registration whose process has exited.
const STALE_SESSION: &str = "22222222-3333-4444-8555-666666666666";
/// The session of a CLI that has not started a prompt yet.
const WAITING_SESSION: &str = "44444444-3333-4444-8555-666666666666";
const CLAUDE_VERSION: &str = "2.1.330";
const CODEX_VERSION: &str = "0.167.1";
const CODEX_MODEL: &str = "gpt-6.1-sol";
const CODEX_WINDOW: u64 = 400_000;

const AGY_MODEL: &str = "gemini-synthetic-flash";
/// The agy step types of a user input, a planner response and a
/// `run_command` call, and the step statuses running and done.
const AGY_INPUT: i64 = 14;
const AGY_PLANNER: i64 = 15;
const AGY_COMMAND: i64 = 132;
const AGY_RUNNING: i64 = 2;
const AGY_DONE: i64 = 3;

const GROK_MODEL: &str = "grok-synthetic-build";
const GROK_WINDOW: u64 = 256_000;

const CURSOR_MODEL: &str = "cursor-synthetic-high";
const CURSOR_WINDOW: u64 = 256_000;

impl Machine {
    pub(in super::super) fn happen(&mut self, at: u64, step: Step) {
        match step {
            Step::Registration(status) => {
                let writer = &self.processes[WRITER].info;
                let registration = json!({
                    "pid": writer.key.pid,
                    "sessionId": SESSION,
                    "cwd": self.project,
                    "procStart": writer.key.started.to_string(),
                    "pidDomain": self.pid_domain(),
                    "kind": "interactive",
                    "entrypoint": "cli",
                    "status": status,
                    "version": CLAUDE_VERSION,
                    "startedAt": writer.started_at_ms,
                    "statusUpdatedAt": at,
                });
                let path = self.sessions().join(format!("{}.json", writer.key.pid));
                write(&path, &registration.to_string(), at);
            }
            Step::StaleRegistration => {
                let gone = self.style.key(4100, 7);
                let registration = json!({
                    "pid": gone.pid,
                    "sessionId": STALE_SESSION,
                    "cwd": self.project,
                    "procStart": gone.started.to_string(),
                    "pidDomain": self.pid_domain(),
                    "kind": "interactive",
                    "entrypoint": "cli",
                    "status": "idle",
                    "version": CLAUDE_VERSION,
                    "startedAt": at - 2 * HOUR,
                    "statusUpdatedAt": at,
                });
                let path = self.sessions().join(format!("{}.json", gone.pid));
                write(&path, &registration.to_string(), at);
            }
            Step::WaitingRegistration => {
                let waiting = &self.processes[WAITING].info;
                let registration = json!({
                    "pid": waiting.key.pid,
                    "sessionId": WAITING_SESSION,
                    "cwd": self.project,
                    "procStart": waiting.key.started.to_string(),
                    "pidDomain": self.pid_domain(),
                    "kind": "interactive",
                    "entrypoint": "cli",
                    "status": "idle",
                    "version": CLAUDE_VERSION,
                    "startedAt": waiting.started_at_ms,
                    "statusUpdatedAt": at,
                });
                let path = self.sessions().join(format!("{}.json", waiting.key.pid));
                write(&path, &registration.to_string(), at);
            }
            Step::RootStarted => {
                let record = json!({"type": "user", "sessionId": SESSION, "cwd": self.project,
                    "version": CLAUDE_VERSION, "timestamp": iso(at),
                    "message": {"role": "user", "content": "Synthetic request."}});
                append(&self.transcript.clone(), &record.to_string(), at);
            }
            Step::RootCall(call) => {
                let mut record = assistant(&call, at, None);
                record["message"]["effort"] = json!("high");
                append(&self.transcript.clone(), &record.to_string(), at);
            }
            Step::NativeStarted {
                id,
                agent_type,
                description,
                parent,
            } => {
                let mut meta = json!({"agentType": agent_type, "parentAgentId": parent});
                if let Some(description) = description {
                    meta["description"] = json!(description);
                }
                let dir = self.session_dir.join("subagents");
                fs::create_dir_all(&dir).unwrap();
                write(
                    &dir.join(format!("agent-{id}.meta.json")),
                    &meta.to_string(),
                    at,
                );
                append(
                    &dir.join(format!("agent-{id}.jsonl")),
                    &child_header(id, parent, at).to_string(),
                    at,
                );
            }
            Step::NativeCall(id, call) => {
                let path = self.session_dir.join(format!("subagents/agent-{id}.jsonl"));
                append(&path, &assistant(&call, at, Some(id)).to_string(), at);
            }
            Step::NativeFinished(id) => {
                let path = self
                    .session_dir
                    .join(format!("subagents/agent-{id}.meta.json"));
                let mut meta: serde_json::Value =
                    serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
                meta["finished"] = json!(true);
                write(&path, &meta.to_string(), at);
            }
            Step::MemberStarted { id, label } => {
                let run = self.run();
                let journal = run.join("journal.jsonl");
                if !journal.exists() {
                    fs::create_dir_all(&run).unwrap();
                    append(&journal, r#"{"type":"launched"}"#, at);
                }
                let started = json!({"type": "started", "key": format!("v2:{id}"), "agentId": id,
                    "label": label, "phase": "Verify"});
                append(&journal, &started.to_string(), at);
                let meta = json!({"agentType": "workflow-agent", "description": label,
                    "isBuiltIn": true, "model": "opus", "requestNonInteractive": true,
                    "requestShape": "foreground", "spawnDepth": 1, "workflowPhase": "Verify"});
                write(
                    &run.join(format!("agent-{id}.meta.json")),
                    &meta.to_string(),
                    at,
                );
                append(
                    &run.join(format!("agent-{id}.jsonl")),
                    &child_header(id, None, at).to_string(),
                    at,
                );
            }
            Step::MemberCall(id, call) => {
                let path = self.run().join(format!("agent-{id}.jsonl"));
                append(&path, &assistant(&call, at, Some(id)).to_string(), at);
            }
            Step::ThreadCreated {
                thread,
                title,
                source,
                originator,
                role,
                parent,
            } => {
                let id = THREADS[thread];
                let day = iso(at);
                let rollout = self.codex.reader.path.join(format!(
                    "sessions/{}/{}/{}/rollout-{}-{id}.jsonl",
                    &day[0..4],
                    &day[5..7],
                    &day[8..10],
                    day[..19].replace(':', "-"),
                ));
                fs::create_dir_all(rollout.parent().unwrap()).unwrap();
                let root = parent.map_or(id, |parent| THREADS[parent]);
                let header = json!({"timestamp": iso(at), "type": "session_meta", "payload": {
                    "id": id, "session_id": root, "timestamp": iso(at), "cwd": self.project,
                    "originator": originator, "cli_version": CODEX_VERSION, "source": source,
                    "model_provider": "openai"}});
                append(&rollout, &header.to_string(), at);
                let source = match source {
                    serde_json::Value::String(text) => text,
                    other => other.to_string(),
                };
                self.state
                    .execute(
                        "INSERT INTO threads (id, cwd, source, agent_role, model, model_provider,
                            reasoning_effort, cli_version, history_mode, tokens_used, updated_at_ms,
                            rollout_path, title, originator, first_user_message)
                         VALUES (?1, ?2, ?3, ?4, ?5, 'openai', 'high', ?6, 'paginated', 0, ?7, ?8,
                            ?9, ?10, 'Synthetic request.')",
                        params![
                            id,
                            self.project,
                            source,
                            role,
                            CODEX_MODEL,
                            CODEX_VERSION,
                            at as i64,
                            rollout.to_str().unwrap(),
                            title,
                            originator,
                        ],
                    )
                    .unwrap();
                if let Some(parent) = parent {
                    self.state
                        .execute(
                            "INSERT INTO thread_spawn_edges VALUES (?1, ?2, 'open')",
                            params![id, THREADS[parent]],
                        )
                        .unwrap();
                }
                self.rollouts.insert(thread, (rollout, [0; 3]));
            }
            Step::TurnStarted(thread, ordinal) => {
                self.history
                    .execute(
                        "INSERT INTO thread_turns (thread_id, turn_id, rollout_ordinal, status,
                            started_at, root_turn_id)
                         VALUES (?1, ?2, ?3, 'inProgress', ?4, ?2)",
                        params![
                            THREADS[thread],
                            turn_id(thread, ordinal),
                            ordinal,
                            (at / 1_000) as i64
                        ],
                    )
                    .unwrap();
                self.thread_updated(thread, at);
            }
            Step::TurnCompleted(thread, ordinal) => {
                self.history
                    .execute(
                        "UPDATE thread_turns SET status = 'completed', completed_at = ?3
                         WHERE thread_id = ?1 AND turn_id = ?2",
                        params![
                            THREADS[thread],
                            turn_id(thread, ordinal),
                            (at / 1_000) as i64
                        ],
                    )
                    .unwrap();
                self.thread_updated(thread, at);
            }
            Step::Tokens(thread, Turn(input, cached, output), rate_limits) => {
                let (rollout, total) = self.rollouts.get_mut(&thread).unwrap();
                for (sum, add) in total.iter_mut().zip([input, cached, output]) {
                    *sum += add;
                }
                let usage = |[input, cached, output]: [u64; 3]| {
                    json!({"input_tokens": input, "cached_input_tokens": cached,
                        "cache_write_input_tokens": 0, "output_tokens": output,
                        "reasoning_output_tokens": 0, "total_tokens": input + output})
                };
                let mut record = json!({"timestamp": iso(at), "type": "event_msg", "payload": {
                    "type": "token_count", "info": {
                        "total_token_usage": usage(*total),
                        "last_token_usage": usage([input, cached, output]),
                        "last_usage_includes_reasoning": true,
                        "model_context_window": CODEX_WINDOW}}});
                if let Some(rate_limits) = rate_limits {
                    record["payload"]["rate_limits"] = rate_limits;
                }
                let rollout = rollout.clone();
                let tokens = total[0] + total[2];
                append(&rollout, &record.to_string(), at);
                self.state
                    .execute(
                        "UPDATE threads SET tokens_used = ?2 WHERE id = ?1",
                        params![THREADS[thread], tokens as i64],
                    )
                    .unwrap();
                self.thread_updated(thread, at);
            }
            Step::ClaudeAccount(usage) => {
                let mut account = json!({"oauthAccount": {"accountUuid": CLAUDE_ACCOUNT,
                    "organizationUuid": CLAUDE_ORGANIZATION, "organizationType": "claude_max"}});
                if let Some(utilization) = usage {
                    account["cachedUsageUtilization"] = json!({"accountUuid": CLAUDE_ACCOUNT,
                        "fetchedAtMs": at, "utilization": utilization});
                }
                // Beside the default home, as Claude Code keeps it.
                let path = self.dir.path().join(".claude.json");
                write(&path, &account.to_string(), at);
                let credentials = json!({"claudeAiOauth": {"accessToken": CLAUDE_TOKEN,
                    "refreshToken": "sk-ant-ort01-synthetic-sample-refresh",
                    "expiresAt": at + 8 * HOUR, "scopes": ["user:inference", "user:profile"],
                    "subscriptionType": "max", "accountUuid": CLAUDE_ACCOUNT,
                    "organizationUuid": CLAUDE_ORGANIZATION}});
                let path = self
                    .claude
                    .reader
                    .path
                    .join(crate::claude_sign_in::CREDENTIALS_FILE);
                write(&path, &credentials.to_string(), at);
            }
            Step::Statusline => {
                let record = json!({"session_id": SESSION, "written_at": at,
                    "context_window_size": null, "rate_limits": {
                        "five_hour": {"used_percentage": 6, "resets_at": CLAUDE_FIVE_HOURS / 1_000},
                        "seven_day": null}});
                let path = statusline(self.dir.path()).join(format!("{SESSION}.json"));
                write(&path, &record.to_string(), at);
            }
            Step::AntigravitySignIn => {
                antigravity_sign_in(&self.antigravity.reader.path, true, at);
            }
            Step::AgyCreated => {
                let conversations = self.antigravity.reader.path.join("conversations");
                // The open connection keeps them beside the database, as agy
                // does while it has the conversation loaded.
                for suffix in ["db-wal", "db-shm"] {
                    touch(&conversations.join(format!("{AGY}.{suffix}")), at);
                }
                let uri = format!(
                    "file:///{}",
                    self.project.trim_start_matches('/').replace('\\', "/")
                );
                self.agy_summaries
                    .execute(
                        "INSERT INTO conversation_summaries (conversation_id, title,
                            workspace_uris, status)
                         VALUES (?1, 'Port the parser', ?2, 'CASCADE_RUN_STATUS_IDLE')",
                        params![AGY, json!([uri]).to_string()],
                    )
                    .unwrap();
            }
            Step::AgyPrompt => {
                self.agy_step(AGY_INPUT, AGY_DONE);
                self.agy_summary("CASCADE_RUN_STATUS_RUNNING", true);
            }
            Step::AgyCall([input, cached, output], tool) => {
                let mut record = json!({"step_index": self.agy_steps.1, "source": "MODEL",
                    "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": agy_time(at),
                    "model": AGY_MODEL, "input_tokens": input, "cache_read_tokens": cached,
                    "output_tokens": output, "content": "Synthetic answer."});
                if tool {
                    record["tool_calls"] = json!([{"name": "run_command",
                        "args": {"CommandLine": "cargo test", "toolSummary": "Run the tests"}}]);
                }
                let logs = self
                    .antigravity
                    .reader
                    .path
                    .join("brain")
                    .join(AGY)
                    .join(".system_generated/logs");
                fs::create_dir_all(&logs).unwrap();
                append(&logs.join("transcript.jsonl"), &record.to_string(), at);
                self.agy_step(AGY_PLANNER, AGY_DONE);
                if tool {
                    self.agy_step(AGY_COMMAND, AGY_RUNNING);
                }
            }
            Step::AgyIdle => self.agy_summary("CASCADE_RUN_STATUS_IDLE", false),
            Step::CursorChat => {
                let store = cursor_store(&self.cursor.reader.path);
                fs::create_dir_all(store.parent().unwrap()).unwrap();
                let meta = json!({"schemaVersion": 1, "createdAtMs": at, "hasConversation": true,
                    "title": "Sort the import queue", "updatedAtMs": at, "cwd": self.project});
                write(&store.with_file_name("meta.json"), &meta.to_string(), at);
                self.cursor_chat
                    .messages
                    .push(json!({"role": "system", "content": "…"}));
                self.cursor_turn(12_400);
            }
            Step::CursorTurn => self.cursor_turn(13_100),
            Step::GrokSession => {
                let dir = grok_files::dir(&self.grok.reader.path, &self.project, GROK_SESSION);
                grok_files::summary(
                    &dir,
                    GROK_SESSION,
                    &self.project,
                    GROK_MODEL,
                    Some("Write the changelog"),
                    &iso(at),
                );
                let mut events = grok_files::start();
                events.extend(grok_files::turn(GROK_MODEL, None, &iso(at + MIN)));
                for event in events {
                    append(&dir.join("events.jsonl"), &event.to_string(), at + MIN);
                }
                grok_files::signals(&dir, 1, 18_400, GROK_WINDOW);
            }
            Step::GrokTurn => {
                let dir = grok_files::dir(&self.grok.reader.path, &self.project, GROK_SESSION);
                for event in grok_files::turn(GROK_MODEL, Some("streaming_text"), &iso(at)) {
                    append(&dir.join("events.jsonl"), &event.to_string(), at);
                }
            }
            Step::Item(thread, kind) => {
                let ordinal: i64 = self
                    .history
                    .query_row(
                        "SELECT COUNT(*) FROM thread_items WHERE thread_id = ?1",
                        [THREADS[thread]],
                        |row| row.get(0),
                    )
                    .unwrap();
                let turn: String = self
                    .history
                    .query_row(
                        "SELECT turn_id FROM thread_turns WHERE thread_id = ?1
                         ORDER BY rollout_ordinal DESC LIMIT 1",
                        [THREADS[thread]],
                        |row| row.get(0),
                    )
                    .unwrap();
                self.history
                    .execute(
                        "INSERT INTO thread_items (thread_id, turn_id, item_id, rollout_ordinal,
                            item_type, updated_at_ordinal, started_at_ms, completed_at_ms,
                            item_json)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?4, ?6, ?7, '{}')",
                        params![
                            THREADS[thread],
                            turn,
                            format!("item-{ordinal}"),
                            ordinal + 1,
                            kind,
                            (at - 4_000) as i64,
                            at as i64
                        ],
                    )
                    .unwrap();
                self.thread_updated(thread, at);
            }
        }
    }

    /// A turn of the Cursor chat that ended, its answer with the `context`
    /// tokens it took.
    fn cursor_turn(&mut self, context: u64) {
        let chat = &mut self.cursor_chat;
        chat.messages.push(cursor_files::prompt());
        chat.messages.push(cursor_files::answer(CURSOR_MODEL));
        chat.context = Some((context, CURSOR_WINDOW));
        cursor_files::store(&cursor_store(&self.cursor.reader.path), CURSOR_CHAT, chat);
    }

    /// The Antigravity conversation's next step. A step that a later one
    /// follows is done.
    fn agy_step(&mut self, kind: i64, status: i64) {
        let (db, next) = &mut self.agy_steps;
        db.execute(
            "UPDATE steps SET status = ?1 WHERE status = ?2",
            params![AGY_DONE, AGY_RUNNING],
        )
        .unwrap();
        db.execute(
            "INSERT INTO steps (idx, step_type, status) VALUES (?1, ?2, ?3)",
            params![*next, kind, status],
        )
        .unwrap();
        *next += 1;
    }

    fn agy_summary(&self, status: &str, busy: bool) {
        self.agy_summaries
            .execute(
                "UPDATE conversation_summaries SET status = ?2, not_fully_idle = ?3,
                    step_count = ?4 WHERE conversation_id = ?1",
                params![AGY, status, busy, self.agy_steps.1],
            )
            .unwrap();
    }

    fn thread_updated(&self, thread: usize, at: u64) {
        self.state
            .execute(
                "UPDATE threads SET updated_at_ms = ?2 WHERE id = ?1",
                params![THREADS[thread], at as i64],
            )
            .unwrap();
    }
}

/// A transcript's assistant record of `call`, of the subagent `agent` when
/// it is one.
fn assistant(call: &Call, at: u64, agent: Option<&str>) -> serde_json::Value {
    let [input, read, write, output] = call.tokens;
    let mut record = json!({"type": "assistant", "sessionId": SESSION, "timestamp": iso(at),
        "message": {"id": call.id, "role": "assistant", "model": call.model,
            "content": [{"type": "text", "text": "Synthetic answer."},
                {"type": "tool_use", "name": call.tool, "input": {}}],
            "usage": {"input_tokens": input, "cache_read_input_tokens": read,
                "cache_creation_input_tokens": write, "output_tokens": output}}});
    if let Some(agent) = agent {
        record["isSidechain"] = json!(true);
        record["agentId"] = json!(agent);
    }
    record
}

/// A subagent transcript's first record: it names the session, the agent
/// and its parent.
fn child_header(id: &str, parent: Option<&str>, at: u64) -> serde_json::Value {
    json!({"type": "user", "isSidechain": true, "sessionId": SESSION, "agentId": id,
        "parentAgentId": parent, "timestamp": iso(at),
        "message": {"role": "user", "content": "Synthetic task."}})
}

/// `ms` as agy writes a moment: RFC 3339 in UTC, to the second.
fn agy_time(ms: u64) -> String {
    let mut at = iso(ms - ms % 1_000);
    at.replace_range(at.len() - 5.., "Z");
    at
}
