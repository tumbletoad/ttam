# JSON schema v9

TTAM's machine-readable output is its wire contract. This page is its field reference.

- The machine-readable schemas (JSON Schema draft 2020-12) are
  [schemas/snapshot-v9.schema.json](../schemas/snapshot-v9.schema.json),
  [schemas/explain-v9.schema.json](../schemas/explain-v9.schema.json),
  [schemas/usage-v9.schema.json](../schemas/usage-v9.schema.json) and
  [schemas/lines-v9.schema.json](../schemas/lines-v9.schema.json).
- Synthetic samples of every document are in [tests/fixtures/json/](../tests/fixtures/json/);
  consumers can replay them in their own tests.

| Command | Document |
|---|---|
| `ttam --json` | one snapshot |
| `ttam --demo --json` | one synthetic snapshot |
| `ttam explain [ID] --json` | one explain report |
| `ttam usage --json` | one usage report |
| `ttam --demo usage --json` | one synthetic usage report |
| `ttam query` | [lines](#lines-ttam-query-and-ttam-stream): a hello, then one snapshot or error per request |
| `ttam stream` | [lines](#lines-ttam-query-and-ttam-stream): a hello, then one snapshot per interval |
| `ttam-core query` | [lines](#lines-ttam-query-and-ttam-stream) as `ttam query` |

- [Versioning](#versioning)
- [Numbers](#numbers)
- [Identity and joins](#identity-and-joins)
- [Snapshot](#snapshot)
- [Explain report](#explain-report)
- [Usage report](#usage-report)
- [Lines: `ttam query` and `ttam stream`](#lines-ttam-query-and-ttam-stream)
- [Validation](#validation)

## Versioning

- `schema_version` is `9`. Each version has its own schema files, named after it.
- Until TTAM 1.0.0 every breaking change of the output raises `schema_version`: a field renamed,
  retyped or removed, or a value whose meaning changes.
  - An added field, enum value or row kind does not.
  - Nothing is kept for an earlier version.
  - The schemas, this reference and the samples always change together, and `schema_version`
    names the shape that is printed.
- From 1.0.0 on, changes within a schema version are additive only (new fields, new enum values
  and new row kinds), and anything else needs a new `schema_version`.
- Consumers ignore fields they do not know, and treat an enum value they do not know as unknown.
  The published schemas allow both. Every enum below is an open set.
- Every field listed here is always present. A value that is unknown is `null`, never omitted.
- Array order carries no meaning unless stated. `events` is newest first; `cpu_history` and
  `timeline` are oldest first.
- Timestamps use Unix epoch milliseconds (UTC). Durations such as `collection_ms` are in milliseconds.

## Numbers

**Integers.** Every integer in the output is within JavaScript's safe range, so `JSON.parse` reads
it exactly: 0 to 2^53 − 1 (9007199254740991). The one exception is the request ID that an answer
of `ttam query` repeats, which can also be negative, down to −(2^53 − 1).

**Identities that might not fit** are canonical decimal strings: ASCII digits, no sign, no leading
zeros (except `0`), at most 18446744073709551615 (an unsigned 64-bit value).

- The schema's pattern accepts exactly that set, and a `not` rule also rejects a newline, because
  some regex engines, such as Python's, let `$` match before a final newline.
- That is the process creation token `started`. A Windows creation FILETIME is about 1.3 × 10^17
  and would lose digits as a JavaScript number.
- Compare these strings as strings, or parse them with `BigInt`, never with `Number`.

**Counts and sizes** cannot reach 2^53 in practice. As a guarantee, an optional value beyond the
range (only possible with damaged provider data) is reported as `null`, and a required one
saturates at 2^53 − 1.

**Fractions.** `cpu_percent`, `used_percent` and `load_average` are fractional JSON numbers.

## Identity and joins

TTAM separates four identities.

### Process: `ProcessKey`

`{"pid": 4242, "started": "134388558000000011"}`. The PID plus the native creation token: Linux
start ticks, the Windows creation FILETIME or the macOS start in microseconds since the epoch.

- Two keys name the same process only when both fields are equal, so a reused PID never matches an
  old key.
- `started` is opaque; compare it for equality only.
- Linux start ticks count from boot, so on Linux compare keys only within one boot. Row IDs carry
  the boot for you (see below).

### Home: `homes[]` and `home_id`

A home is one provider storage location, such as `~/.claude` or `~/.codex-work`, found by TTAM or
configured (see [Provider homes](guide.md#provider-homes)). `homes` lists every home, also
configured homes that are not present and homes that could not be looked at.

- `id` is `<provider>-<16 hex digits>`, for example `codex-927ea2de9834d4ce`. It is derived from
  the provider and the home's absolute path, never from the label. Treat it as opaque and do not
  compute it yourself.
- The ID stays the same across runs and releases while the path stays the same. Renaming a label
  keeps the ID. Moving the home changes it.
- Path normalization:
  - On Windows the comparison ignores case, the `\\?\` prefix, `/` versus `\` and a trailing
    separator. Elsewhere the path is compared exactly, without a trailing `/`.
  - A home that exists is listed by its resolved path, links followed, and its ID derives from
    that.
  - A configured home that does not exist yet is listed under its configured path. When it
    appears, it is resolved once: its ID can differ from the one it had while absent, when
    resolution changes its normalized path, and when it resolves to a home already listed the two
    are one home under the configured label. From then on its path and ID are stable for the run.
- `path` is the absolute local path, without the Windows `\\?\` prefix.
  - It is there so a consumer can map a home to its own configuration, for example the home it
    launches agents with. A hash alone would force every consumer to reimplement TTAM's path
    normalization.
  - The output is local and already contains project paths. Treat it as local data: do not send it
    elsewhere or log it, and redact it before sharing output.
- `label` (and `profile` on rows and account usage) is a display name. Never use it as an identity.

### Conversation: `conversation`

`{"provider": "claude", "home_id": "claude-0a9f66380f8f74f2", "session_id": "11111111-2222-4333-8444-555555555555"}`.
This is the join key for a conversation. `session_id` is the Claude session UUID, the Codex thread
ID or the Antigravity conversation ID. Provider plus session ID is not enough: two homes can hold
the same ID.

- Child agents (`kind` `subagent` or `workflow_agent`) carry their parent's conversation. Their own
  provider ID is `child_id`.
- A Codex child thread, spawned by another thread, and a subagent of Antigravity or Grok are
  conversations of their own, each with its own ID. Their link to the parent is `parent_row_id`.
- Several rows can share one conversation: its child agents, and a conversation that is open in
  several Claude processes. Each process has its own row; `shared_with` on a row names the process
  that accounts the transcript.

### Row: `row_id`

A row is one agent hosted by one process incarnation: a conversation's own agent, or a child agent
inside it. A session is a row once TTAM has seen evidence in its files that it started a prompt,
and stays one while it is observed. Until then its process is a helper.

- `row_id` is unique within a snapshot and stable across snapshots for the same row. It is an
  opaque string; do not parse it. Use the structured fields instead.
- `parent_row_id` is the row ID of the parent row in the same snapshot, or `null` for a root. If
  TTAM can no longer observe a parent, the child's `parent_row_id` is `null` and a note says so.
- A row ID never names a different row later, because it includes the full process identity.
  - On Linux it also names the boot: a short hash of the kernel's boot ID
    (`/proc/sys/kernel/random/boot_id`). Start ticks restart at every boot, so after a reboot the
    same PID and ticks are another process and get another row ID.
  - A Windows creation FILETIME is absolute and needs no boot.
  - If the boot ID cannot be read, Linux row IDs are unique within one boot only.
- TTAM can verify its own row IDs: `ttam kill` checks the process and, on Linux, the boot before
  acting.

#### When a row keeps its ID

| Row | Keeps its row ID while | Gets a new row ID when |
|---|---|---|
| Claude session (`session`) | the same process incarnation hosts the same conversation in the same home | the process restarts (also `--resume` in a new process), or the CLI switches conversation in place (`/clear`, `/resume`) |
| Claude subagent (`subagent`) | its parent process incarnation lives and the provider still reports the agent; keyed by the agent ID | the parent process restarts |
| Claude workflow member (`workflow_agent`) | as for subagents; keyed by workflow run and agent ID | the parent process restarts or a new run starts |
| Codex thread (`session`), also a spawned child thread | the same process incarnation owns the thread | another process takes the thread over, for example after a restart |
| Conversation open in several Claude processes | each process has its own row with its own stable ID | as for Claude sessions |
| Host process with several threads (Codex app server, T3 Code) | each thread has its own row; they share `owner` | as for Codex threads |

- A row that disappears and later returns under the same process and identity gets the same row ID
  again.
- The `--demo` rows use short synthetic row IDs. They follow the same uniqueness and stability
  rules.

### Joining rows to your own records

1. Map each of your homes to a `homes[].id` through `path`.
2. For a session you launched, select the rows whose `conversation` equals your provider, home ID
   and session or thread ID. There can be several: the conversation's own row (`child_id` is
   `null`) in one or more processes, plus its child agents. For usage, prefer the row whose
   `shared_with` is `null`.
3. A child agent belongs to your record only through its parent: follow `parent_row_id` until you
   reach a row with a `null` `child_id`, then use that row's link. A child that is a conversation of its
   own has a `null` `child_id` too; link it through `parent_row_id` the same way.
4. Track rows across snapshots by `row_id`, and conversations by `conversation`.

### Actions

`actions` lists what this snapshot's evidence supports offering for each row. An empty list
means no action is known to be available. Ignore actions you do not recognise.

- `end` means TTAM saw a verified session with its own CLI process and found no reason to
  refuse it in this pass. Subagents, workflow members (`workflow_agent`) and child threads
  sharing that process would end too. A shared server or a child in a parent's process
  has no such action. Cursor and Grok sessions never offer `end`. See
  [What it refuses](guide.md#what-it-refuses) for the reasons.
- Use the list as a hint for what to show. In a query or stream, wait for `settling` to be
  false before offering an action. TTAM may still refuse it when it checks again. Demo rows
  describe a simulation.
- Snapshots never act. `ttam query` and `ttam stream` accept no actions. `ttam kill` takes a
  row ID, collects again and checks the process identity immediately before acting. The
  browser uses its own [confirmation](guide.md#in-the-browser-view) through `web/api.schema.json`.

## Snapshot

A snapshot is an observation across a bounded collection interval, not an atomic view of the whole
system.

### Top level

| Field | Type | Meaning |
|---|---|---|
| `schema_version` | `9` | Schema version. |
| `captured_at_ms` | integer | When collection finished. |
| `generation` | integer | Collection counter of this TTAM process. It starts again after a restart. |
| `collection_ms` | integer | How long collection took. |
| `host` | string | Host name, for display. |
| `load_average` | `[number, number, number]` or null | 1, 5 and 15 minute load averages on Linux; null elsewhere. |
| `homes` | array of Home | Every home. |
| `agents` | array of Agent | Agent rows. |
| `ended_sessions` | array of EndedSession | Rows that ended with no row above them, and that this TTAM process last read within the hour, the one read last first, at most 100. |
| `helpers` | array of Helper | Provider processes that own no row, among them the processes of sessions with no prompt seen, and each T3 Code process with threads that wait for their delegates. |
| `resources` | array of ResourceUsage | CPU and memory, exactly once per process that owns rows. |
| `diagnostics` | array of Diagnostic | Coverage gaps and limits of this observation. |
| `events` | array of Event | Recent lifecycle events of this TTAM process, newest first, at most 30 (see below). |
| `account_usage` | array of AccountUsage | Plan limits: one entry per home whose usage is read (see below). |

- **`events`**: what changed between two passes. The first pass of a process adds none, nor does a
  pass of `ttam query` or `ttam stream` after a rest of more than a minute, and the next pass is
  told against them.
- **`account_usage`**: one entry per home whose usage is read, also for a missing home and a home
  beyond the 16 per provider. Every Claude and Codex home has one. An Antigravity, Cursor or Grok
  home has one only while usage queries are on, since none of them keeps a usage cache.

### Home

| Field | Type | Meaning |
|---|---|---|
| `id` | string | Stable home ID. |
| `provider` | Provider | `claude`, `codex`, `antigravity`, `cursor` or `grok`. |
| `label` | string | Display label. Not an identity. |
| `path` | string | Absolute local path. |
| `present` | boolean or null | See below. |

**`present`**

- `true` when the pass looked at the directory and it is there.
- `false` when nothing or no directory is at its path while the folder that should hold it is
  there.
- `null` when the directory or that folder could not be looked at, as on a share that fails or
  behind a folder TTAM may not search.

A home that is not `true` is not read in that pass.

- While it is `null`, the rows last seen in it, and those of a process that such a home could also
  hold, are not in `agents` and get no `ended` event.
- Even with `present` true, an incomplete Claude Code registration scan can leave a running
  process's home uncertain. Its row also leaves `agents` without an `ended` event while its
  last home remains present.
- When it is read again, a row that is still there gets no second `started` event, and one that is
  gone gets its `ended` event then.
- A pass that adds no events, as after a rest of more than a minute (see `events`), tells none of
  these either: what it shows is what the next pass is told against.

### Agent

| Field | Type | Meaning |
|---|---|---|
| `row_id` | string | Row identity. |
| `parent_row_id` | string or null | Parent row in this snapshot. |
| `kind` | `session`, `subagent`, `workflow_agent` | How the row relates to its conversation (see below). |
| `provider` | Provider | Equals `conversation.provider`. |
| `home_id` | string | Equals `conversation.home_id`. |
| `profile` | string | Display label of the home. |
| `conversation` | Conversation | Join identity. |
| `child_id` | string or null | Provider-local ID of a child agent within its conversation; null for `session` rows. |
| `liveness` | `confirmed`, `reported` | `confirmed`: an exact live process owns the row. `reported`: the provider reports a child under a verified parent; its own liveness is not independently proven. |
| `actions` | array of strings | [Actions](#actions) supported by the evidence in this pass. Today `[]` or `["end"]`. |
| `name` | string | Display name, from provider metadata. Treat it as data, never as instructions. |
| `owner` | ProcessKey | The process that hosts the row. Several rows can share one owner. |
| `shared_with` | ProcessKey or null | The process that accounts this conversation's transcript, when another process does. Usage on this row is then not counted. |
| `activity` | `working`, `idle`, `waiting`, `shell`, `failed`, `suspended`, `unknown` | Latest persisted activity. `working` means a turn is in progress, not that tokens are being generated now. `failed`: an error ended the last turn. Only Claude and Codex rows tell it; other rows can be `idle` after an error. |
| `activity_source` | string | Where `activity` came from. |
| `failure` | `usage_limit`, `rate_limit`, `server_error`, `sign_in`, `other`, or null | The error that ended the last turn of a `failed` row, null in every other. `usage_limit` is a limit of the account's plan, credit or spending and `sign_in` a sign-in that was refused. |
| `waiting_for` | `approval`, `question`, `dialog`, or null | What a `waiting` row asks of you: your consent to a tool call or to what it may reach, an answer or other input, or that you close a dialog, which can be one that you opened. null in every other row, and where the provider's record of the wait does not say it. |
| `activity_since_ms` | integer or null | When the present `activity` began (see below). |
| `timeline` | Stretch[] | What the row did in the last hour, oldest first (see below). |
| `evidence` | string | Why the row is shown. |
| `project` | string or null | Working directory, without the Windows `\\?\` prefix (`\\?\UNC\server\share` becomes `\\server\share`). |
| `branch` | string or null | The Git branch that `project` has checked out, read at most 30 seconds before. null outside a repository, on no branch, and where that time passed without an answer, as while a session's drive does not give one. |
| `worktree_of` | string or null | Where `project` is in a linked Git worktree: the same folder beside the `.git` of its repository, so in the main checkout, or around a bare repository that is named `.git`. It need not exist there. Read with `branch`. null in the main checkout, in a worktree of a submodule or of a repository that is not in a `.git` folder, and where `branch` is null for want of an answer. |
| `surface` | string or null | Where the session runs (see below). null when no evidence names it. An open set. |
| `surface_source` | string or null | The evidence that named `surface`, for example `Codex thread row originator "T3 Code"`. null while `surface` is null. For people; the text may change. |
| `model` | string or null | Model name. |
| `effort` | string or null | Reasoning effort. |
| `version` | string or null | Provider CLI version. |
| `agent_type` | string or null | Provider's agent type, for example `Explore`. |
| `last_activity_ms` | integer or null | Latest persisted activity time. |
| `last_tool` | string or null | Latest tool name. |
| `started_at_ms` | integer or null | When the row's agent started (see below for Grok, Claude subagents and Antigravity). |
| `usage` | Usage | Token observations. |
| `notes` | array of string | Caveats for this row. |

**`kind`**: `session` is the conversation's own agent: a Claude session process, a Codex thread,
also a spawned child thread, or a conversation of Antigravity, Cursor or Grok, also a subagent's,
which is a conversation of its own.

**`activity_since_ms`** is the provider's own record where it keeps one: the time of a Claude
registration's status or of the error that ended its turn, the start or end of a Codex or Grok turn,
the end of a Cursor turn, or a Grok approval request or your answer to it. A Cursor process that
resumed a chat has it idle since the process started, while `last_activity_ms` keeps the end of the
turn before. Without a record it is the `captured_at_ms` of the collection in which TTAM saw that
`activity` begin, and null where it can have begun unseen: in a row that was already there, after
`unknown`, and after a minute in which TTAM made no collection or could not read or identify the
row's home. Without a recorded date an `activity` that ends and begins again between two collections
goes on without a break. `activity_since_ms` is null for `unknown`.

**`timeline`** holds stretches of `activity` with a start (`since_ms`) and `waiting_for`.
For a wait, `waiting_for` is the row's value on the last collection that saw that wait, even
after the session resumes or ends. A change of reason alone does not start a new wait. For
other states and waits with no recorded reason the value is null.

Each stretch lasts until the next one begins. The last one is the row's present `activity`.
The first begins where TTAM first saw the row, or
where the provider dates the activity it then had, though not before `started_at_ms`, so it can be
older than the hour. More than a minute in which TTAM made no collection or could not read the row's
home is `unknown`, and so is the time in which a T3 Code thread that waited for its delegates had no
process, or a session had no row until the same process opened it again. A later date of the
provider's can only shorten such time, or place a change between two collections: it never alters
what a collection read. So the last stretch can begin after `activity_since_ms`, where that is the
start of a turn that has stopped or waited since. A row has at most 100 stretches: the oldest go
first. The first collection of a run gives one.

If two collections both see `waiting`, or both `failed`, the provider may date the second
question or error after the last collection that saw the first. With dates for both, TTAM
starts another stretch of that state at the new date. If the first stretch began at that
last collection, it keeps that one millisecond. Any remaining time in between is
`unknown`. Two stretches of either state can therefore be adjacent. The second question
or error also counts as entering the state for `events`.

**`surface`** by provider:

- **Claude**: the session registration's `entrypoint` (for example `cli`, `t3-code`,
  `claude-vscode` or `sdk-ts`), else its `kind`.
- **Codex**: the thread's `originator`, the client name it was started under, with known clients
  normalized and any other name as the provider wrote it.
  - Known clients: `T3 Code` is `t3-code`, `codex_exec` is `exec`, `codex-tui` is `cli`,
    `codex_vscode` is `vscode`, `Codex Desktop` is `codex-desktop`.
  - Without an originator, the thread's `source`: `vscode`, which the Codex app-server writes for
    every client, is reported as `app-server`. A source that names a subagent is no surface.
- **Antigravity**: `cli` for `agy` without a subcommand. For a session of `agy acp`, the executable
  name of the program that started the server, without its extension or a note in parentheses,
  lowercase with words joined by `-` (`T3 Code (Beta).exe` is `t3-code`), or `acp` when that
  program is not known.
- **Cursor**: `cli` for a chat of the Cursor CLI.
- **Grok**: `cli` for `grok` without a subcommand. For a session of `grok agent stdio`, the name of
  the program that started it, as for Antigravity, or `acp` when that program is not known.

**`started_at_ms`** for Grok: the later of the process's start and the session's creation, so a
session opened with `/new` begins at its creation and a resumed one at its process's start.

**`started_at_ms`** for a Claude subagent: the later of the process's start and the first dated
record of its transcript that names its session and itself.

**`started_at_ms`** for Antigravity:

- The start of the CLI or worker process for its own root conversation, which can differ from when
  that conversation began.
- For a subagent, the time of the transcript's first record when it is not older than the
  process's latest possible start, and null otherwise.
- Null for a session an `agy acp` server serves, which nothing dates, and when no summary row tells
  a subagent from a root.

### Conversation

| Field | Type | Meaning |
|---|---|---|
| `provider` | Provider | Provider. |
| `home_id` | string | Home. |
| `session_id` | string | Claude session UUID, Codex thread ID or Antigravity conversation ID, at most 128 characters. |

### ProcessKey

| Field | Type | Meaning |
|---|---|---|
| `pid` | integer | Process ID. |
| `started` | decimal string | Native creation token. |

### Usage

All fields are null while unknown. Cumulative totals are never context.

| Field | Type | Meaning |
|---|---|---|
| `input_tokens` | integer or null | Input tokens of the latest observed request totals. |
| `output_tokens` | integer or null | Output tokens of the latest observed request totals. |
| `cache_read_tokens` | integer or null | Cache read tokens. |
| `cache_write_tokens` | integer or null | Cache write tokens. |
| `context_tokens` | integer or null | Latest observed context footprint. |
| `context_capacity` | integer or null | Context window size. |
| `stored_total_tokens` | integer or null | A provider's stored cumulative total. |
| `observed_at_ms` | integer or null | When the request totals were observed. |
| `source` | string or null | Where the request totals came from. |
| `context_source` | string or null | Where `context_tokens` came from. |
| `context_observed_at_ms` | integer or null | When `context_tokens` was observed. |
| `output_since_start` | integer or null | Output tokens observed since this TTAM process first saw the row (see below). |
| `output_last_hour` | integer or null | Output tokens of the last hour, with those of the row's subagents (see below). |
| `output_counted_since_ms` | integer or null | Since when the first of those tokens is counted, which can be before that hour. |
| `context_capacity_source` | string or null | Where `context_capacity` came from: a provider measurement or the documented model table. |

**`output_since_start`** counts per row: when another process takes over a conversation, its new
row starts at zero. A row that was not shown for a while keeps its count. It is null when TTAM let
go of what it had counted, and, for Antigravity, for every row of a process after TTAM let go of
one of its rows.

**`output_last_hour`** adds up what `output_since_start` grew by in the last hour, to the minute, in
the row and in every row below it. A row that ends leaves its part to its parent. So do not add the
rows below a row to it. It leaves out calls from before TTAM first read the row. It is null until
TTAM has read the count of the row itself twice or one of its subagents wrote, so also in one-shot
output, and again once TTAM could read no count for an hour. In the first hour of a TTAM process,
and for a row that began since, it covers the time since `output_counted_since_ms`: that of the row
or of the subagent that was counted first.
The provider's records say when the tokens were written, however late a pass reads them. Only a
record without a time, or a Codex session that recorded more between two passes than TTAM reads
back, leaves a time in which nobody can place them. They count while all of that time is in the
hour. After that the hour of every row begins at its end, and `output_counted_since_ms` says so.
Such times of several sessions that overlap are one. When a Claude Code session recorded more
between two passes than TTAM reads back, it is not known how many tokens were skipped, so the hour
of every row begins at the later pass at once.

### EndedSession

A row that ended with no row above it, and that a collection last read within the hour. Any other
row that ends leaves what it wrote to a row above it. So these and the rows of `agents` whose
`parent_row_id` is null count no token twice: add them up for what TTAM can tell of the last hour.

That is not always all of it. What TTAM cannot tell of for now is in neither, such as a session
whose home cannot be read, or a T3 Code thread that waits for its delegates without a process of its
own. And TTAM keeps at most 100 rows here: past that it drops those read longest ago.

| Field | Type | Notes |
|---|---|---|
| `row_id` | string | The row it had. No row of `agents` has it: a session that the same process opens again has its row again, and is not here. Its hour goes on there. |
| `provider`, `home_id`, `name`, `project`, `worktree_of` | | As the [row](#agent) had them. |
| `last_seen_ms` | integer | When a collection last read it. The last stretch of its `timeline` lasts until then. |
| `timeline` | Stretch[] | As the row's. |
| `output_last_hour`, `output_counted_since_ms` | integer or null | As the row's, in its [usage](#usage). |

### Helper

| Field | Type | Meaning |
|---|---|---|
| `owner` | ProcessKey | The helper process. |
| `label` | string | What it is, for example `Codex app server`, or `T3 Code thread` (`2 T3 Code threads`) for a T3 Code process whose threads wait for their delegates. |
| `detail` | string or null | Extra detail, for display. For a process whose sessions show no prompt it says so, for example `no prompt seen, sdk-cli session`; for waiting T3 Code threads how many delegates they wait for, for example `waiting for 2 delegates`. |
| `provider` | Provider or null | Provider. |
| `cpu_percent` | number or null | CPU use, as for ResourceUsage. |
| `rss_bytes` | integer | Resident memory. |
| `cpu_history` | array of number | Known CPU percentages, as for ResourceUsage. |

### ResourceUsage

| Field | Type | Meaning |
|---|---|---|
| `owner` | ProcessKey | A process that owns rows. |
| `cpu_percent` | number or null | CPU use in percent of one core (see below). |
| `rss_bytes` | integer | Resident memory, counted once for all rows of this process. |
| `cpu_history` | array of number | The known CPU percentages since the latest rest of more than a minute, oldest first, at most 24. Empty while none is known. |

**`cpu_percent`** is CPU use in percent of one core, since the reading TTAM kept for the process,
at least 200 ms earlier; it can exceed 100 on several cores. It is null while no rate is known:

- at the first pass that sees the process (so in every one-shot run);
- at a pass less than 200 ms after the kept reading, which stays, so the next rate covers the time
  since it;
- at a pass that could not read the process's CPU time and at the one after it, since the
  measurement starts again;
- at the pass after a rest of more than a minute, whose reading the next rate starts from.

### Diagnostic

| Field | Type | Meaning |
|---|---|---|
| `severity` | `info`, `warning`, `error` | Severity. |
| `source` | string | What it is about: a home, such as `codex:spare`, or something else, such as `plan usage` or `TTAM` itself. It is for display and not a key. |
| `message` | string | What is missing or limited. |

### Event

| Field | Type | Meaning |
|---|---|---|
| `at_ms` | integer | When TTAM observed it. |
| `kind` | `started`, `ended`, `waiting`, `failed`, `suspended` | Row first observed, no longer observed, or entering the named state. |
| `provider` | Provider | Provider of the row. |
| `home_id` | string | ID of the row's home. |
| `row_id` | string | Opaque ID of the row, also used in `agents` and `ended_sessions`. |
| `name` | string | Row name at the time. |
| `waiting_for` | string or null | The reason recorded at the time of a `waiting` event, with the same values as the row's `waiting_for`. Otherwise null. |
| `failure` | string or null | The error recorded at the time of a `failed` event, with the same values as the row's `failure`. Otherwise null. |
| `model` | string or null | The row's model at the time. A row that had none yet gives the event the first model it reports later. |
| `effort` | string or null | The row's reasoning effort, taken with its model. |

Use `kind` to decide what happened and `row_id` to find the row. Names can change or repeat.
The event keeps its details even when the row has left both lists. An `ended` event records
the loss of the row. Its process may still be running.

A row first observed waiting, failed or suspended has at most `started`.
A row that leaves `failed` and comes back to its latest error adds none if the provider's
record dates that error or names its turn. A session that never became a row has no event.
A T3 Code thread that waits for its delegates while T3 Code ended its process does not end,
and the row of its next turn does not start (see the [guide](guide.md#t3-code-threads)).

### AccountUsage

| Field | Type | Meaning |
|---|---|---|
| `provider` | Provider | Provider. |
| `home_id` | string | The home this reading belongs to. |
| `profile` | string | Display label of the home. |
| `same_account` | string or null | The first listed home signed in to the same account (see below). |
| `plan` | string or null | Plan name. |
| `windows` | array of UsageWindow | Every limit of the account (see below). Empty without a reading. |
| `observed_at_ms` | integer or null | When the reading was taken. |
| `source` | string | Where the reading shown comes from (see below). |
| `note` | string or null | Caveat, for example that an earlier reading is shown because the home's Antigravity, Cursor CLI or Grok CLI sign-in has expired. |
| `status` | AccountStatus | Query state. |
| `reset_credits` | ResetCredits or null | The usage resets of a Claude account (see below). |
| `output` | AccountOutput or null | What the home's agents wrote on the account in the last hour (see below). |

- **`same_account`** is the `home_id` of the first listed home of the same provider that is signed
  in to the same account, where another listed home is: every entry of one account names the first
  of them, itself included. null when the home is alone or its account is not known. While a home's
  sign-in cannot be read, its account is the one read last.
- **`windows`**: account-wide windows first, then scoped ones in the order the provider lists them,
  in the order TTAM first read them where they come from several records.
- **`source`**: a query of TTAM's own or a record the provider wrote, which is that of the record
  that gives `observed_at_ms`. Where `observed_at_ms` is set it begins with `live ` while the
  reading is live and with `cached ` once it is not.
- **`reset_credits`**: read beside its usage with the home's saved sign-in.
  - null where they are not asked (every other provider, Claude without live usage or with
    `requests = false`), and before the first read has finished while the home's sign-in check
    succeeds.
  - An object can come before any request was made: one with only `error` when the sign-in check
    or the read of the sign-in failed, or the sign-in is not read here, and one with only
    `unavailable` when the read asked nothing.

### UsageWindow

One limit on an account's plan usage, over one period.

**Scope.** A window without `scope` covers the whole account, such as Claude's and Codex's
five-hour and weekly windows. A window with a `scope` covers part of it, such as Claude's weekly
limit for one model family, an Antigravity model family, the part of a Cursor plan used by Cursor's
own models or by other models, a product of a Grok plan, or an extra Codex bucket.

- Every Antigravity window has a scope.
- One scope can have several windows, for example a five-hour and a weekly one, and several scopes
  can have windows of the same kind.
- A scope, or the whole account, has at most one window of each kind, and of kind `other` one of
  each `label` and length.
- Show a scoped window with its scope: it never stands for the whole account.

**One window from several reports.**

- Where one record (one answer, cache record, status line file or rollout record) reports one of
  them more than once, they are one window: the higher share used, with the `resets_at_ms`,
  `window_minutes` and `limited` that either gives.
- Where several records of the account report it, the window listed is the newest record's, and of
  two records of one time the one read last; it is listed with its own `observed_at_ms`, so it can
  show a lower share than an older record did.
- A newer record at a share no lower, read before the older record's window has ended, reports
  the same window. It keeps the older record's `resets_at_ms` and `limited` where it gives none.

**End.** A window has ended once its reset has passed, or without a reset time once its length has
passed since it was read.

**Kind.** `kind` follows from `window_minutes` when the provider states it:

| `window_minutes` | `kind` |
|---|---|
| less than a day | `session` |
| 6 to 8 days | `weekly` |
| 28 to 32 days | `monthly` |
| anything else | `other` |

Without a length the kind comes from what the provider calls the window.

- Codex's `primary` window is then `session`, or `monthly` on the Free and Go plans, or, where
  neither its bucket nor its account names a plan, `other` with the `label` `primary`; its
  `secondary` window is `weekly`.
- Claude's model-scoped limits without a length are `weekly`.
- A window that lacks a length or a reset time is still listed, with those fields null.

| Field | Type | Meaning |
|---|---|---|
| `scope` | string or null | What part of the account's usage the limit covers, as the provider names it, for example a model family. null for the whole account. Scopes that differ only in case are one scope. |
| `kind` | `session`, `weekly`, `monthly`, `other` | How long the window runs. |
| `label` | string or null | The provider's name for a window of kind `other`, when it gives one. |
| `used_percent` | number | Share of the window used at this window's `observed_at_ms`. |
| `window_minutes` | integer or null | Window length, when the provider states it. |
| `resets_at_ms` | integer or null | When the window resets, when the provider says. A past value means the reading is from an earlier window. |
| `limited` | string or null | Why this window blocks usage, when the provider says so (see below). The account's own reached limit is `status.limited`. |
| `observed_at_ms` | integer | When this window was read. Can be older than the account's `observed_at_ms` (see below). |
| `earlier` | object or null | An earlier reading of the same window, with its own `used_percent` and `observed_at_ms` (see below). |

- **`earlier`**: the oldest reading of the last hour that this TTAM took of the window, 15 minutes or
  more before `observed_at_ms`, so the two say how fast the window fills now. null when it took none
  such: in one-shot output, after a reset, and for a sign-in that names no account. Two readings are
  of one window when both name the same length and the same reset, to a minute, and were taken
  within it, so without `resets_at_ms` there is none.
  Two sources can round one share differently, so its share can be up to one point above the
  window's.
- **`limited`**: Codex marks a whole extra bucket, so each of its windows carries the mark. When
  the same provider record gives a reason for the account and the account-wide window it names,
  such as Claude's `weekly_limit` and its weekly window, the reason ends with that window.
- **`observed_at_ms`**: for example, the Claude status line updates only the account-wide windows,
  so scoped windows keep the time of the cache or query they came from. A passive Codex bucket
  keeps the time of its own newest rollout record.

### AccountStatus

| Field | Type | Meaning |
|---|---|---|
| `live` | boolean | See below. |
| `refreshing` | boolean | A live query is running. |
| `limited` | string or null | Which limit is reached (see below). |
| `limit_from_window` | boolean | True when `limited` repeats an account-wide window's reason. False for an independent account restriction or no limit. |
| `credits` | Credits or null | Credit balance. |
| `error` | string or null | Why the latest live query failed, or why the home, its sign-in or its account could not be read, which needs no query (see below). |
| `retry_at_ms` | integer or null | The earliest moment TTAM may ask the home again after a refusal (see below). |
| `unavailable` | string or null | Why no plan usage is read for the account, as the latest live answer or the home's own settings said (see below). Not an error. |
| `extra_usage` | string or null | Extra usage state. |
| `unusable_sign_in` | string or null | Why the home's saved sign-in is not used and nothing was asked, as the latest live query or the home's own settings said (see below). An open set. |

**`live`**: the time the reading shows, `observed_at_ms`, is under five minutes before the
output's `captured_at_ms` and not after it, whoever read it, and nothing says it may not be the
home's account's: TTAM could look at the home and read its sign-in, and no outcome since the
reading that `error` says at once.

- A record the provider wrote itself, such as Claude Code's saved answer, the Claude status line
  cache or a Codex rollout, as `source` says, is live only when TTAM could also tell the sign-in's
  account.
- An answer TTAM asked for the home is that home's usage, whoever the account is.
- A sign-in damaged, locked or removed since says nothing of whose the reading is: it stays live
  for up to five minutes, then the row says why.
- A sign-in TTAM found unusable since, as `unusable_sign_in` says, ends the liveness of TTAM's own
  reading at once, while a record the provider wrote stays live by this rule. With
  `overridden_by_settings` the entry has no reading at all, so `live` is false.
- The same for every provider, with live queries or without.

**`limited`** gives the provider's reason for the whole account where it names no window the same
record reports. Otherwise it repeats the reason of an account-wide window that still runs, if
any. When `limit_from_window` is true, use the windows' reasons and reset times as time passes.
An independent restriction can have the same wording and outlast the window. The account's
`observed_at_ms` can come from an older window.

**`error`**: a reading shown beside it is from an earlier query or a cache. Said only while the
reading is not live.

- An outcome that says the reading may not be the home's account's is said at once and ends its
  liveness until the provider answers for the sign-in seen or the sign-in changes:
  - the query read another sign-in than the one checked;
  - the provider answered signed out for a sign-in that names an account;
  - the credential or the answer proved to be another account's or organization's;
  - or Antigravity, Cursor or Grok did not accept the sign-in.
- Anything else, such as a failure, a refusal, a timeout, a service that cannot be reached or a
  sign-in the query could not read, says nothing of a reading under five minutes old.

**`retry_at_ms`**: while the provider's service has turned a request of TTAM's for the home away
and that refusal still holds it, the earliest moment TTAM may ask the home again.

- A Claude home's usage and its usage resets ask one endpoint, so a refusal of either holds both
  and the later moment counts.
- Fixed when the refusal is taken, so successive outputs carry the same value.
- null otherwise: once the moment has come, or the next request has started. Set also while the
  reading is live.
- What the service did is in `error` once the reading is not live, and in `reset_credits.error`
  for a refusal of the resets.

**`unavailable`**: for example an API key sign-in, a signed-out home, an Antigravity, Cursor CLI or
Grok CLI sign-in that has expired before any reading, or such a sign-in that names no account,
which is never asked. With `overridden_by_settings` it names the setting, never its value.

**`unusable_sign_in`**:

- `expired`: its token has expired and the provider's own tool renews it.
- `names_no_account`: it names no account, so whose usage it would read is unknown.
- `not_read_here`: it may be kept where TTAM does not read it, such as the macOS keychain, or a
  setting or second login picks one TTAM does not read. Whether one is saved is unknown. Nothing
  failed: a sign-in or configuration file TTAM cannot read is an `error`.
- `overridden_by_settings`: the home's own `settings.json` sets something that may have Claude Code
  sign in with another account than the saved one, or with none. TTAM finds this in the file, so it
  is said without a query, with live queries or not. The entry then shows nothing of the saved
  account: `plan`, `observed_at_ms` and `same_account` are null and `windows` is empty.

With an earlier reading that is no longer live `note` says so in words, and without one
`unavailable` does. null when the sign-in was not found unusable, and while the reading shown is
live.

### AccountOutput

What the agents of an entry's home wrote in the last hour while the home was signed in to this
account, as [`output_last_hour`](#usage) counts it. TTAM goes by the home's saved sign-in: when it
finds another account there, or one where it could tell none before, the entry starts over with the
next minute, or after a time in which nobody can place the tokens. When a sign-in cannot be read for
a while and then names the same account as before, what was written meanwhile can be on it. A session
that still runs on the sign-in before counts for the new account from then on. null while no session
of the home is counted, so also in one-shot output, until that next minute, and while the sign-in
cannot be read or names no account. A [usage report](#usage-report) has no sessions, so there it is
always null. For an account with several homes, add up its entries.

| Field | Type | Meaning |
|---|---|---|
| `output_last_hour` | integer | Output tokens of the last hour, of all sessions. |
| `output_counted_since_ms` | integer | Since when the first of those tokens is counted, which can be before that hour. |
| `sessions` | array of SessionOutput | The sessions that wrote them, the one that wrote the most first. |

### SessionOutput

| Field | Type | Meaning |
|---|---|---|
| `row_id` | string | A row of `agents` whose `parent_row_id` is null, or one of `ended_sessions`. |
| `output_last_hour` | integer | What it wrote on this account in this home, with its subagents: more than 0. The row's own `output_last_hour` also has what they wrote elsewhere. |

### ResetCredits

The usage resets a Claude account holds, a fact of its own beside the account's usage: its reading
has its own time, and its failure leaves the usage as it is. Where Claude's usage service is asked
for the usage, the resets are read in the same answer.

| Field | Type | Meaning |
|---|---|---|
| `reading` | Resets or null | The latest reading for the account signed in, kept with its own time after a read that failed or asked nothing. null before the first one, which is unknown, not zero. |
| `error` | string or null | Why the newest finished read failed, before or after its request, or why the latest check of the home's sign-in could not read it (see below). |
| `unavailable` | string or null | Why the newest finished read gave no count, when that is not a failure (see below). null when `error` is set. |

**`error`**, for example:

- the saved sign-in could not be read or changed while it was read, names another account or
  organization than the account file, or is not read here because Claude Code may sign in with
  something else (see [Claude usage](account-usage.md#claude));
- or Claude's usage service failed or did not say how many resets the account holds.

**`unavailable`**, either:

- TTAM asked nothing because the sign-in has expired, none is saved, or it or the account file
  names no account or no organization;
- or the service answered that the account is not eligible for usage resets.

### Resets

| Field | Type | Meaning |
|---|---|---|
| `available` | integer | The resets the account can use. |
| `next_expires_at_ms` | integer or null | When the first of them stops being usable. null when it holds none or none of them ends. A past value means the count can be lower now. |
| `observed_at_ms` | integer | When they were read. Independent of the account's `observed_at_ms`. |

### Credits

| Field | Type | Meaning |
|---|---|---|
| `has_credits` | boolean | Credits are available. |
| `unlimited` | boolean | Credits are unlimited. |
| `balance` | string or null | Balance as the provider formats it. |

## Explain report

`ttam explain [ID] --json` prints why each detection candidate was shown, rejected or left
unknown. It is a debugging aid; its `reason` and `details` texts are for people and may change.

| Field | Type | Meaning |
|---|---|---|
| `schema_version` | `9` | Schema version. |
| `captured_at_ms` | integer | When collection finished. |
| `homes` | array of Home | Every home. |
| `verdicts` | array of Verdict | Decisions matching the optional ID. |
| `diagnostics` | array of Diagnostic | Coverage diagnostics of the same collection. |

### Verdict

| Field | Type | Meaning |
|---|---|---|
| `provider` | Provider | Provider. |
| `home_id` | string or null | The home whose collection made the decision; null when no home's collection made it. |
| `subject` | string | What was decided on, for example `session`, `process` or a registration file name. |
| `status` | `shown`, `rejected`, `unknown` | Decision. |
| `reason` | string | Why. |
| `process` | ProcessKey or null | The candidate process. |
| `session_id` | string or null | The candidate's session or thread ID. |
| `row_id` | string or null | The row a `shown` decision produced. |
| `details` | array of string | Identifiers and sources, never content. |

## Usage report

`ttam usage --json` prints the plan usage of every home whose account is read. It collects no
session rows; Codex's cached rate limits come from its session files.

- By default each account is queried live first; `--cached` reports only what the providers cached
  (see [Account usage](account-usage.md)).
- Antigravity, Cursor and Grok cache nothing, so with `--cached`, or with their queries off, their
  homes are left out.
- The command exits with 3, after printing the report, when a listed home has neither a reading
  nor an answer that its account has no plan usage (`status.unavailable`), or no home is listed. A
  failed query that left an earlier reading still counts as a reading.

| Field | Type | Meaning |
|---|---|---|
| `schema_version` | `9` | Schema version. |
| `captured_at_ms` | integer | When the readings were collected. |
| `homes` | array of Home | Every home whose account is read, as in a snapshot. |
| `account_usage` | array of AccountUsage | One entry per home, as in a snapshot, also for a home beyond the 16 per provider whose usage is read. |
| `diagnostics` | array of Diagnostic | Coverage gaps: the configuration, the process scan that finds homes, and the account readers. |

Map an entry to its account through `home_id` and `homes[].path`. An entry without
`observed_at_ms` has no reading: `status.unavailable`, `status.error` or `note` says why. A reading
that is not live (`status.live` false) can be old: compare `observed_at_ms` with `captured_at_ms`.

## Lines: `ttam query` and `ttam stream`

`ttam query` is a child process that a consumer starts and talks to over its standard input and
output: the consumer asks for a snapshot, and TTAM answers with one. How often it asks is its pace.
`ttam-core query`, the program of [TTAM Core](embedding.md), writes and reads the same lines by the
same rules. Its settings are its arguments: where this section names the configuration, it has
none.

- Between requests no pass runs and it waits for its input, while an account query that an earlier
  pass started may still finish.
- Its start reads the configuration and builds the collector, which with usage queries on looks up
  the providers' executables without starting one.

`ttam stream` writes the same lines at an interval and reads nothing. Both are passive: no action
ever runs from them.

Every line is one compact JSON object in UTF-8, ended by `\n` and flushed. Diagnostics go to
standard error. The schema of the lines TTAM writes is
[schemas/lines-v9.schema.json](../schemas/lines-v9.schema.json).

### Lines TTAM writes

| Line | Fields |
|---|---|
| hello | `type` `hello`, `version` (string, for display), `build` (the commit, string or null, for display), `schema_version` (`9`), `query_version` (`2`) |
| snapshot | `id` (the request's ID, null in `ttam stream`), `type` `snapshot`, `settling` (boolean), `usage` (`cached` or `live`), `snapshot` (exactly the object `ttam --json` prints) |
| waiting | `id` (the ID of the request whose pass waits, null in `ttam stream` and while no request waits), `type` `waiting`, `subject` (what the pass waits for, in words, for display only), `since_ms` (when what it waits for last moved) |
| error | `id` (the request's ID, or null when it had none that can be repeated), `type` `error`, `code` |

- A consumer reads a line's `type` before anything else, and skips a line whose `type` it does not
  know without checking the rest of it, so that a new kind of line needs no new version.
- A consumer fits a build when `schema_version` and `query_version` equal what it reads.
- `query_version` rises with every breaking change of these lines or their rules, as
  `schema_version` does for the snapshot: a changed field or rule of a line type, not a line type
  added.
- `version` and `build` are for display only.

### Requests (`ttam query`)

| Request | Fields |
|---|---|
| get | `id`: an integer from −(2^53 − 1) to 2^53 − 1, which the answer repeats. `type` `get`. `usage`: `cached` (the default) or `live`. |
| end | `type` `end`. It gets no answer, also with an ID: every other field, `id` and `usage` too, is ignored. |

**Lines.** A request is one line of at most 64 KiB, not counting its line end: `\n`, or `\r\n`.

- A `\r` is part of a line end only directly before the `\n`, so a `\r` that the end of input
  follows counts against the bound.
- Bytes after the last line end, before the end of input, are one more line.
- A line that is empty or holds nothing but JSON whitespace (space, tab, carriage return) is
  ignored. Any other line that is not JSON, such as a form feed, gets `bad_json`.
- One byte order mark (U+FEFF) at the start of the first line is skipped, as RFC 8259 allows, and
  counts against the bound. A mark anywhere else outside a string is not JSON.

**Fields.**

- **An ID** is a JSON number whose value is an integer in that range, in any notation JSON allows:
  `-0` and `0.0` are 0, `1e0` and `10e-1` are 1. The value is read from the digits as written,
  never rounded, so `1.5` and `1.0000000000000001` are no ID, and neither is a number outside the
  range or a string such as `"7"`. An answer writes the ID as a plain integer.
- **Other fields** of a request are ignored: they are skipped without being read into values, so
  neither their numbers (`1e1000`) nor their depth can change the answer. Nesting has no limit of
  its own within the 64 KiB of a line. Of a field given twice, the last counts. A field name means
  what its escapes spell, so `"\u0069d"` is `id`, and a name that spells no Unicode text, such as
  `"\ud800"`, is another field.
- **`type` and `usage`** mean what their escapes spell too. A string that spells no Unicode text,
  such as `"\ud800"`, is still a string, one that names nothing TTAM knows: as `type` it gets
  `unknown_type`, as the `usage` of a `get` `bad_request`. A `type` that is no string gets
  `bad_request`.

### Rules of the conversation

#### The first line

`hello` is the first line. It needs no collection and is queued before any other line, also when
standard input is already closed, so a health check can start `ttam query` with a closed input and
read that one line, and no pass runs. When the configuration cannot be read or is invalid, or on
Unix the signal handlers cannot be installed, no `hello` is written, standard error says why, and
the exit code is 1.

#### Answers

A `get` is answered by exactly one `snapshot` or `error` line, from a pass that starts after TTAM
read the request. That pass looks at the sessions afresh.

- Account usage read from the providers' own files (Claude Code's `.claude.json`, Codex's session
  files) is looked at again at most every 10 seconds, so an answer can show an account reading that
  lags those files by up to 10 seconds.
- Each account's `observed_at_ms` says when its reading was taken.

#### Order and `busy`

- Requests are served one at a time, in the order read. While one is served, one more may wait,
  and a further one is answered at once with `busy`.
- A request no longer counts once its pass has finished, before its answer is written, so a
  consumer that has read an answer can send another at once.
- Answers can arrive out of request order, so a consumer gives requests that are outstanding
  together distinct IDs and matches answers by `id`. TTAM does not check this: requests with the
  same ID get answers that cannot be told apart. An ID can be used again once its answer has
  arrived.

#### `waiting` lines

- A pass that has stood still for 5 seconds, such as one held by a home on a network share that
  does not answer, writes one `waiting` line, before its snapshot line, which follows when the read
  returns.
- So does building the collector, before the first pass, naming the first request that waits for
  it.
- A pass that moves on and stands still again on another read writes another.
- `subject` reads after "waiting for": it names a home as the diagnostics do, such as
  `codex:spare`, or says what else the pass reads, such as `the folder /srv/share/.codex` or
  `the process list`, and for a step TTAM has no name for it says what was read before it, such as
  `a step after codex:spare`, or `a step of collection` before any named read. It is for display
  and not a key.
- A `waiting` line answers no request: the request still gets its one answer, and the rules for
  `busy` do not change.
- TTAM does not end or skip the read, and while it hangs no other request is served.

#### `settling`

`settling` is TTAM's own statement that this snapshot may be incomplete and is worth asking again.
When it says so is not part of the contract. Today:

- the first pass of a process;
- a pass after a rest of more than a minute;
- and a pass in which a bounded read ran out of its budget: a Claude read of its byte budget, a
  Claude home's registration pass that did not read every registration, or the Codex metadata of
  its time budget.

#### `usage` in a request

`usage` in a request permits or forbids starting the account queries that are due on this pass
(see [Account usage](account-usage.md)).

- `live` does not wait for them: the answer carries the reading TTAM has, each account's
  `status.refreshing` says whether a query runs for it, and a later answer carries its result.
- While a home's sign-in stays the same, it is asked at most once a minute in one process, whatever
  the pace, also when two homes are signed in to one account.
- A home whose sign-in changes, to another account or to none, is asked at once, in the next pass
  that permits it, and its minute starts again from then.
- With `cached` no query starts, and the result of one already running is still shown when it
  arrives.

#### `usage` in an answer

`usage` in an answer is the permission the pass applied: `live`, unless the request said `cached`
or usage queries are off for this process. Then it is `cached`, never an error. It does not say
whether a query started. Usage queries are off:

- in `ttam query`, with `--no-live-usage`, with `[usage] live = false` and no `--live-usage`, or
  with no provider asked: each has `usage = false`, or every kind of route that asks it turned off
  by `requests` and `programs` or their flags ([Account usage](account-usage.md#when-ttam-asks));
- in `ttam-core query`, without `--live-usage`, or with no provider asked: each has `--no-usage`,
  or every kind of route that asks it turned off by `--no-usage-requests` and
  `--no-usage-programs`.

The flags win over the file, as in [Account usage](account-usage.md).

#### Errors

| Code | When |
|---|---|
| `bad_json` | the line is not JSON in UTF-8 |
| `too_long` | a request over 64 KiB, skipped to its line end |
| `unknown_type` | |
| `bad_request` | a request that is not an object, has no `type` string, or a `get` without an ID or with an unknown `usage` |
| `busy` | |

An error repeats the request's ID whenever a line within the bound is a JSON object with an ID.

#### The end

The end: end of input, or an `end` request, or standard input that cannot be read. It counts from
the moment TTAM reads it.

- Standard input is read apart from the pass, so an end is read as soon as it arrives, unless
  output that is not read holds the input back (see below): then it is read only once the output
  takes lines again, or the stall ends TTAM first.
- A request being served or waiting gets no answer, unless its answer was being queued at that
  moment, and the exit code is 0.
- Every answer and error queued by then is still written if the output takes it within a quarter
  of a second of the end, and then TTAM exits, whatever the pass or an account query is doing. The
  system's timer and, on a loaded machine, its scheduler add to that bound
  ([measured](design.md#the-machine-interface)).
- That bound, or the stall below, can cut a line short, so after an end the bytes after the last
  line end are not a line and a consumer drops them.
- On Unix, SIGINT, SIGTERM and SIGHUP end it the same way, from the moment `hello` is written.

#### Account query processes at the end

The processes of account queries end with TTAM.

- On Windows they are born in a job that the system ends with it, however it ends.
- On Linux their process groups are ended at every end above and when a panic ends it.
- In two cases the kernel ends only the query process itself, and not a process it started: when
  TTAM dies without running its exit (SIGKILL, another signal it does not handle, an abort), and
  for a query process being started at the end, whose group the exit has not read.
- No end reaches a process that left its query's process group.

#### Output that is not read

One writer and a queue of 8 lines.

- A line that finds the queue full waits for room, and while an error waits no further request is
  read, also no end, so a burst of requests holds back its own input instead of growing the queue.
- When a line cannot be written within 10 seconds, or when the output is closed, TTAM ends as
  above.
- A closed output is noticed at the next write: `ttam query` writes nothing while no request
  comes, so a consumer that is done closes standard input or sends `end`, and closing only standard
  output leaves an idle `ttam query` running until its next answer.

#### Exit codes and `generation`

- Exit codes: 0 for a clean end, 2 when the arguments were not understood (as a build without
  `ttam query` answers), anything else for a failure.
- `generation` rises within one process and starts again in a new one. Order snapshots by arrival,
  and never join CPU history, events or output counts across two processes.

### `ttam stream`

`ttam stream` writes `hello`, then one snapshot line per pass, with `id` null. It reads nothing on
standard input.

- **Interval.** `--interval`, else `interval_seconds`, else 1 second on Linux and macOS and 3 on
  Windows, is the least time between the starts of two passes: when a pass, or the write of its
  line to an output that waits, takes longer, the next pass starts at once, and no snapshot is
  made up for.
- **A reader that falls behind** gets the lines waiting in the queue described under output that
  is not read, several at once and some intervals old: `captured_at_ms` dates each.
- **The end.** It ends as `ttam query` does when its output is not read or closed, and on Unix on
  SIGINT, SIGTERM and SIGHUP.
- **Usage.** It starts account queries only when asked: with `--live-usage`, or with
  `[usage] live = true` in the configuration.
  - The flags win over the file, `--live-usage` over `live = false` and `--no-live-usage` over
    `live = true`, and a configuration without `[usage] live` never makes it query.
  - A provider with `usage = false` in its table is never queried.
  - `usage` on each line says which permission applied.

### Recorded conversations

[query-usage-on.jsonl](../tests/fixtures/json/query-usage-on.jsonl) and
[query-usage-off.jsonl](../tests/fixtures/json/query-usage-off.jsonl) are two conversations of
invented data, blessed with the samples: one with usage queries on, one with a configuration that
has them off. Each line is one record:

| Record | Meaning |
|---|---|
| `{"from":"ttam","line":"…"}` | A line TTAM writes, without its line end. |
| `{"from":"consumer","line":"…"}` | A line the consumer writes. |
| `{"from":"consumer","close":"input"}` | The consumer closes TTAM's standard input. |
| `{"from":"ttam","exit":0}` | TTAM exits with this code and writes nothing more. |

In the conversation with usage queries off, the pass stands still on a home for longer than 5
seconds, so a `waiting` line comes before its snapshot.

**What the recordings are.** Each conversation is a run one process could make: its snapshots
follow from each other as one collector's passes do, with their counters, events and account
states.

- Every Claude, Codex, Antigravity and Cursor row in them, and in the synthetic snapshot and
  explain samples with their decisions, is what TTAM's own readers make of invented provider files:
  token counts, context and capacity, model, activity and its source, evidence, notes and every
  text. A row changes between two passes only because a record was added to those files.
- Every account entry of these samples and of the usage report sample is what the account readers
  and the account query service make of invented account files, sign-ins and provider answers:
  plan, windows, source, note and every status flag.
- The lines TTAM writes are in the order of that run. Answers to requests sent together may arrive
  in another order, as the rules allow.

**The invented machine** has:

- a Claude;
- two Codex homes, one of them missing;
- an Antigravity home with one conversation in an ACP server that T3 Code started;
- a Cursor home with one chat of the CLI, whose state is unknown and whose context grows with a
  turn that ends before the fourth pass, its worker server, and a second CLI before its first
  prompt, which shows no chat and has the decision `explain` gives such a process;
- a Claude CLI whose session shows no prompt, which is a helper;
- and a Grok home with one TUI session, idle after its first turn and working in a turn that
  begins before the fourth pass.

Without usage queries, none of the last three has an account entry.

In the last snapshot of the conversation with usage queries on, a session of the provider
`example`, which no provider is, has just started, with its home and its account: a provider is an
open set, and a consumer shows what it does not know.

## Validation

- `cargo test` validates the demo snapshot, the samples, every line of the recorded conversations,
  provider rows built from synthetic fixtures and `ttam`'s `--demo --json`, `usage --json` and
  `query` output with a strict test validator
  ([crates/ttam-core/src/wire/schema_check.rs](../crates/ttam-core/src/wire/schema_check.rs)).
  Strict mode rejects fields and enum values the schema does not document, so a change in Rust must
  update the schema.
- `uv run --locked --script tools/schema/validate.py` checks the samples and every record of the
  recorded conversations with the reference `jsonschema` package. It prints only counts and JSON
  paths.
  - Add `--ttam PATH` for `--demo --json` and `--demo --json usage`.
  - Add `--live` for this machine's `--json`, `explain --json` and `usage --json --cached`.
  - Add `--self-test` to confirm that broken documents are rejected.
- After an intended change, refresh the samples with `TTAM_BLESS=1 cargo test json_samples` and
  review the diff.
