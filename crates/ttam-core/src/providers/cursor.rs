//! Cursor CLI sessions. A chat is live only while a process of the CLI holds
//! its store, `chats/<bucket>/<id>/store.db`, open (docs/design.md). The
//! chat's `meta.json` and its store only describe a chat whose owner was
//! found that way; neither proves one. The store proves a chat idle and never
//! working (docs/design.md says why). The Cursor IDE keeps its composers in a
//! database that its main process holds for every window at once, so nothing
//! ties a composer to a process, and none is shown.

mod arguments;
#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "it writes the provider's databases"
)]
pub(crate) mod fixture;
mod store;
#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "the tests write the provider's databases"
)]
mod tests;

pub use arguments::{Mode, config_dir, is_cli_script, label, mode};
pub(crate) use store::TURN_OPEN;

use super::held::{
    HeldCollector, HeldProvider, Layout, Ownership, Row, Sessions, read_json, runs_in,
};
use crate::model::{
    Activity, Diagnostic, Home, ProcessInfo, ProcessKey, Prompt, Provider, ProviderResult,
    VerdictStatus,
};
use crate::platform::FileOwners;
use serde::Deserialize;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use store::Turn;

#[cfg(not(test))]
const COLLECTION_BUDGET: Duration = Duration::from_millis(200);
/// Under a fully parallel test run a wall-clock budget would defer reads at
/// random.
#[cfg(test)]
const COLLECTION_BUDGET: Duration = Duration::from_secs(30);
/// What a Cursor process without a row may still hold.
const NOT_FOUND: &str = "no chat store of this process was found; a CLI holds none before a new chat's first prompt, and a chat it resumed is looked for among the older chat stores and may not be found yet";

/// The note on a row whose process's arguments do not tell whether it is
/// the CLI with a chat, which leaves its surface and start unknown.
fn mode_note(mode: Mode) -> Option<&'static str> {
    match mode {
        Mode::Cli | Mode::Worker | Mode::Acp => None,
        Mode::Unclear => Some(
            "Its process's first word may be a subcommand or a one-word prompt, so whether it is the Cursor CLI with a chat is not known, and with it the surface and when it took up this chat.",
        ),
        Mode::Unknown => Some(
            "Its process's arguments could not be read, so whether it is the Cursor CLI with a chat is not known, and with it the surface and when it took up this chat.",
        ),
    }
}

/// A folder of `chats/`: the MD5 of the working directory, in hex.
fn bucket(name: &str) -> bool {
    name.len() == 32 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A chat's `meta.json`, as far as it is read.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Meta {
    cwd: Option<String>,
    title: Option<String>,
    is_subagent: Option<bool>,
}

/// The chats of the Cursor CLI.
#[derive(Default)]
pub struct Cursor;

pub type CursorCollector = HeldCollector<Cursor>;

impl HeldProvider for Cursor {
    /// A chat lives in `chats/<bucket>/<id>/`, and its store is asked about
    /// only with its `-wal` beside it, which a clean exit removes.
    const LAYOUT: Layout = Layout {
        provider: Provider::Cursor,
        dir: "chats",
        folder: bucket,
        held: "store.db",
        sign: "store.db-wal",
        session: "chat",
        file: "chat store",
        evidence: crate::platform::CURSOR_OWNER,
        limit: "limit: a chat that a Cursor CLI process resumed in place may not have been found",
    };

    /// A forced stop leaves the `-wal`, and a CLI that resumes such a chat
    /// opens it in place without changing the folder.
    fn find(
        sessions: &mut Sessions,
        home: &Home,
        source: &str,
        processes: &[&ProcessInfo],
        ask: impl FnOnce(&[PathBuf], &[ProcessKey]) -> FileOwners,
    ) -> Ownership {
        let mut result = Ownership::default();
        // A worker or ACP server holds no chat of the CLI, so whatever store
        // it holds is no session.
        let chatting: Vec<&ProcessInfo> = processes
            .iter()
            .copied()
            .filter(|p| mode(&p.args).may_chat())
            .collect();
        let ours = |p: &&ProcessInfo| runs_in(p, home);
        let plural = |n: usize| if n == 1 { ("", "s") } else { ("es", "") };
        let servers = processes
            .iter()
            .filter(|p| ours(p) && mode(&p.args) == Mode::Acp)
            .count();
        if servers > 0 {
            let (es, _) = plural(servers);
            result.diagnostics.push(Diagnostic::info(
                source,
                format!(
                    "Sessions of {servers} Cursor ACP process{es} are not shown: TTAM does not read the sessions of the CLI's ACP mode."
                ),
            ));
        }
        if chatting.is_empty() {
            return result;
        }
        let found = sessions.find(
            &Self::LAYOUT,
            &home.path,
            source,
            &chatting,
            |p| p.provider_home.is_none() || ours(&p),
            ask,
        );
        result.sessions = found.sessions;
        result.diagnostics.extend(found.diagnostics);
        let found_none =
            |p: &&ProcessInfo| !result.sessions.iter().any(|s| s.holders.contains(&p.key));
        let without = chatting
            .iter()
            .filter(|p| ours(p) && mode(&p.args) == Mode::Cli && found_none(p))
            .count();
        if without > 0 {
            let (es, s) = plural(without);
            result.diagnostics.push(Diagnostic::info(
                source,
                format!(
                    "{without} Cursor CLI process{es} show{s} no chat. A CLI holds no chat store before a new chat's first prompt, and a chat it resumed is looked for among the older chat stores and may not be found yet."
                ),
            ));
        }
        result
    }

    fn read(rows: &mut [Row<'_>], source: &str, out: &mut ProviderResult) {
        let deadline = Instant::now() + COLLECTION_BUDGET;
        for row in rows {
            let runs = mode(&row.process.args);
            let meta: Option<Meta> = read_json(&row.session.dir.join("meta.json"));
            // Only the chat's own record names its folder: one CLI process
            // can hold chats of several folders.
            row.named(
                meta.as_ref().and_then(|m| m.cwd.as_deref()),
                meta.as_ref().and_then(|m| m.title.as_deref()),
            );
            let (process, agent) = (row.process, &mut row.agent);
            // A new chat has no store before its first prompt.
            agent.prompt = Prompt::Seen;
            if runs == Mode::Cli {
                agent.surface = Some("cli".into());
                agent.surface_source = Some(
                    "Cursor CLI process with a chat: no subcommand, or agent, ls or resume".into(),
                );
                // The CLI runs its chat from its start, a new one or the one
                // it resumed.
                agent.started_at_ms = Some(process.started_at_ms).filter(|&at| at > 0);
            }
            agent.activity_source = Turn::Unread.source().into();
            if meta.is_none() {
                agent.notes.push(
                    "The chat's meta.json could not be read, so its folder, title and whether it is a subagent's are unknown."
                        .into(),
                );
            }
            if Instant::now() >= deadline {
                out.diagnostics.push(Diagnostic::warning(
                    source,
                    "Cursor metadata collection reached its time budget; remaining sessions have unknown metadata.",
                ));
                agent.notes.push(
                    "The chat's store was not read this pass, as Cursor metadata collection reached its time budget, so its model and context are unknown."
                        .into(),
                );
                out.incomplete = true;
            } else {
                match store::read(&row.session.dir.join("store.db"), deadline) {
                    Ok(store) if store.root => {
                        if store.unread_message {
                            agent.notes.push(
                                "A newer message of the chat's store could not be read, so its model is unknown."
                                    .into(),
                            );
                        }
                        agent.model = store.model;
                        agent.activity_source = store.turn.source().into();
                        if let Turn::Ended { at_ms } = store.turn {
                            agent.activity = Activity::Idle;
                            // The turn may be of a process before this one.
                            agent.activity_since_ms = Some(at_ms.max(process.started_at_ms));
                            agent.last_activity_ms = Some(at_ms);
                        }
                        if let Some((used, window)) = store.context {
                            agent.usage.context_tokens = Some(used);
                            agent.usage.context_source =
                                Some("Cursor chat store: the context tokens its root records".into());
                            if window > 0 {
                                agent.usage.context_capacity = Some(window);
                                agent.usage.context_capacity_source = Some(
                                    "Cursor chat store: the context window its root records".into(),
                                );
                            }
                        }
                    }
                    Ok(_) => agent.notes.push(
                        "The chat's store holds no root TTAM reads, so its model and context are unknown."
                            .into(),
                    ),
                    Err(_) => {
                        out.diagnostics.push(Diagnostic::info(
                            source,
                            "A live Cursor chat's store could not be read this pass; its model and context are unknown.",
                        ));
                        agent.notes.push(
                            "The chat's store could not be read this pass, so its model and context are unknown."
                                .into(),
                        );
                    }
                }
            }
            if let Some(note) = mode_note(runs) {
                agent.notes.push(note.into());
            }
            // Cursor's own mark, which the CLI sets on the chat of a subagent
            // it runs; the parent it records was not observed.
            if meta.as_ref().and_then(|m| m.is_subagent) == Some(true) {
                agent.notes.push(
                    "Cursor marks this chat as a subagent's; its parent chat is not read, so it is shown as a root."
                        .into(),
                );
                out.unobserved_parents.push(agent.id.clone());
            }
            // Only a note: another process may hold the store and run the chat
            // while this one is suspended.
            if process.suspended {
                agent
                    .notes
                    .push("The process it is shown through is suspended.".into());
            }
        }
    }

    fn unowned(process: &ProcessInfo, elsewhere: Option<&str>) -> (VerdictStatus, String) {
        let label = label(process);
        let unknown = |reason| (VerdictStatus::Unknown, reason);
        match (mode(&process.args), elsewhere) {
            (Mode::Cli, Some(elsewhere)) => unknown(format!("{label} {elsewhere}")),
            (Mode::Cli, None) => unknown(format!("{label}: {NOT_FOUND}")),
            (Mode::Worker, _) => (VerdictStatus::Rejected, label.to_owned()),
            (Mode::Acp, _) => unknown(format!(
                "{label}: the sessions of the CLI's ACP mode are not read"
            )),
            (Mode::Unclear, _) => unknown(format!(
                "{label} whose first word may be a subcommand or a one-word prompt: {NOT_FOUND}"
            )),
            (Mode::Unknown, _) => unknown(format!(
                "{label} whose arguments could not be read: {NOT_FOUND}"
            )),
        }
    }
}
