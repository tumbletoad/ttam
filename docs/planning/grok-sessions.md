# Grok sessions

TTAM reads Grok's plan usage but shows no Grok sessions yet. This page holds the plan for showing
them and what was observed for it: Grok CLI 1.0.92 on Windows 11, 2026-11, with a free account,
TUI and `agent stdio` (ACP) sessions. Once the reader is built, these facts belong in the
[design notes](../design.md).

**What it waits for:** qualification on a paid plan. The work still to observe (below) needs more
turns than a free account's weekly limit allows.

## The plan

- **Proof of a live session:** a process that holds `<home>/sessions/<enc>/<id>/events.jsonl` open,
  matched by PID and creation time to a live `grok.exe` or `agent.exe`. Candidates are the
  `events.jsonl` files whose folder was written recently, and those named in
  `active_sessions.json`. Linux reads `/proc/<pid>/fd` (expected, not observed).
- **State** from the tail of `events.jsonl`, for a live session only:
  - `turn_ended` gives idle;
  - `permission_requested` without a later `permission_resolved` gives waiting for approval;
  - `tool_started`, or `phase_changed` to `tool_execution`, gives a tool running;
  - any other phase since `turn_started` gives working.
- **Model, context, folder and title** from the files in the table below. Context capacity is known
  from `signals.json` after the first turn, and unknown before it: the model catalog's default is
  not the session's recorded choice.
- **One process can host several sessions** (after `/new`). CPU and memory count once, and ending
  such a process is refused.
- **A `grok.exe` or `agent.exe` that holds no `events.jsonl`** is a short command (`models`,
  `usage`, `sessions`, a host's poll) or a TUI waiting on the trust prompt: a helper, not a session.
- **Never proof:** rows of `active_sessions.json`, the PID in a `memtrace/<start>-<pid>.jsonl` name
  or in `logs/unified.jsonl`, the write times of `summary.json` or `updates.jsonl`, and an
  `events.jsonl` that ends mid-turn.

## Observed

### Processes

One `grok.exe` per TUI window, and one process for `grok agent stdio`. Its children are each
configured MCP server, a `git` refresh of the plugin marketplace at start, and one PowerShell per
shell tool call. A forced stop of `grok.exe` ended every child within 0.4 s. No leader, daemon,
socket or PID file runs by default.

### Files held open by `grok.exe`

| File | When |
|---|---|
| `sessions/<enc>/<id>/events.jsonl` | from session creation to exit, in every phase, TUI and ACP alike |
| `logs/unified.jsonl`, `logs/mcp/<server>.stderr.log` | the whole process life, by every Grok process |
| `memtrace/<start-unix-s>-<pid>.jsonl` | from about 30 s after start |
| `sessions/<enc>/<id>/terminal/call-<id>-<n>.log` | while that shell tool runs |

Every other session file is written and closed. The handle on `events.jsonl` was gone within
0.4 s of every kind of exit: `/quit`, a closed console and a forced stop.

### The session folder

- `<enc>` is the URL-encoded working folder (a `.cwd` file holds it when the name would pass 255
  bytes); the session ID is a UUIDv7.
- The folder and `events.jsonl` exist within 0.5 s of the process start, before any prompt, except
  in a folder with project configuration, where the trust prompt comes first and they appear only
  after the answer.
- `updates.jsonl` appears at the first prompt.

### `events.jsonl` per phase

It is written in real time. `phase_changed` repeats for every streamed chunk (about 90 lines for
one tiny turn), so it is read from the tail.

| Phase | Last turn-level events |
|---|---|
| Idle before a prompt | only `mcp_*` events |
| Working | `turn_started`, then `phase_changed` to `waiting_for_model`, `streaming_reasoning` or `streaming_text` |
| Waiting for approval | `tool_started`, `phase_changed` to `permission_prompt`, `permission_requested` with no `permission_resolved` |
| Tool running | `permission_resolved {decision, wait_ms}`, `phase_changed` to `tool_execution`; a shell child runs |
| Idle after a turn | `turn_ended {outcome: "completed"}` |

- A call that needs no approval still writes `permission_requested` and `permission_resolved` in
  the same millisecond, with `wait_ms` 0.
- No session-end event is written: after `/quit` the tail ends with `turn_ended`, and after a
  forced stop mid-tool it stays at `tool_execution`.
- `updates.jsonl` (the ACP stream) is no state source: it is written in bursts up to 7 s late, and
  its tool status is `Pending` both for an approval wait and for an auto-allowed call.
- Grok applies the Claude Code permission rules in `~/.claude/settings.json` and a project's
  `.claude/settings.local.json`, so whether a call waits for approval depends on those rules.

### Where the fields are

| Field | Source |
|---|---|
| Model | `summary.json` `current_model_id`, `turn_started.model_id`; `reasoning_effort` in `summary.json` |
| Context tokens now | `updates.jsonl` `params._meta.totalTokens` of the newest chunk; `signals.json` `contextTokensUsed` at turn end |
| Context capacity | `signals.json` `contextWindowTokens` and `contextWindowUsage`, written at the end of each turn |
| Cumulative usage | `usage.json` (the same as `grok usage <session-id>`) |
| Working folder | `summary.json` `info.cwd`, the `<enc>` folder name |
| Title | `summary.json` `generated_title` (after the first turn) |
| Surface | not on disk: only the command line (`grok.exe` against `grok.exe agent stdio`) and the parent process tell TUI and ACP apart |

`summary.json` has no state field.

### `active_sessions.json`

It lists `{session_id, pid, cwd, opened_at}`. Only the TUI writes it, and it has no process start
time. A forced stop or a closed console leaves the row, which stays until the next TUI launch
rewrites the file. A hint, never proof.

## Not observed yet

Subagents (documented as `<id>/subagents/<…>/meta.json` in the parent and the child as a session of
its own), compaction, a larger context window chosen with `/context`, headless `grok -p`, a T3 Code
session with turns, leader mode with its shared daemon, a token refresh, and Linux.
