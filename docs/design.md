# Design notes

What the code cannot say: how each provider behaves, as observed, with its version and date, and why
TTAM's rules are what they are. What a user sees is in the [guide](guide.md), when and how TTAM asks
for account usage in [account usage](account-usage.md).

- [Identity and truth](#identity-and-truth)
- [Runtime](#runtime)
- [Provider homes](#provider-homes)
- [Claude Code](#claude-code)
- [Codex](#codex)
- [Antigravity](#antigravity)
- [Cursor CLI](#cursor-cli)
- [Grok](#grok)
- [T3 Code](#t3-code)
- [Plan usage across providers](#plan-usage-across-providers)
- [Platforms](#platforms)
- [Git](#git)
- [Provider databases](#provider-databases)
- [Configuration](#configuration)
- [Ending a session](#ending-a-session)
- [The machine interface](#the-machine-interface)
- [The web view](#the-web-view)
- [Terminal UI](#terminal-ui)

## Identity and truth

- **A process** is its PID plus its native creation token. Creation tokens are decimal strings,
  because a Windows FILETIME exceeds JavaScript's exact integer range.
- **A home** has a stable ID derived from its provider and path, never from its label.
- **TTAM's own usage queries.** TTAM's own usage query sends only the `initialize` and `get_usage`
  control requests, never a user message, so it has no turn. Nothing in its registration tells it
  from a session that has had none. So its process gets `TTAM_USAGE_QUERY=1` in its environment.
  The mark shows what the process was given, not who started it.

## Runtime

No hung network share, credential store or redirected folder has been observed (2026-11-24). Every
statement here about how an operating system waits is an inference:

- A metadata call or a read on an SMB share whose server stopped answering is expected to wait for
  the client's session timeout: tens of seconds on Windows, and without end on a Linux NFS or CIFS
  mount with hard semantics.
- Such a call cannot be interrupted from another thread, so a pass that makes it waits with it. TTAM
  therefore only says what a pass waits for (`crates/ttam-core/src/watch.rs`; the
  [guide](guide.md#a-home-that-does-not-answer) says what a user sees).

A pass stands still once the innermost mark has stayed the same for 5 seconds. That is twice the
longest healthy single call on record, one ownership question of 2.24 s under full load (see [the
machine interface](#the-machine-interface)).

## Provider homes

`crates/ttam-core/src/homes.rs` finds the homes. Only names are looked at: no file in a home is
opened to decide. What marks each provider's home is in its section.

- A home that went and is used again is a new home, whose sign-in begins when TTAM reads it then:
  what the folder held before, such as a Codex rollout, which names no account, may be another
  account's.
- On Windows 11 with Rust 1.99 (2026-11-23) a missing drive gave `ERROR_PATH_NOT_FOUND`, a missing
  share `ERROR_BAD_NET_NAME` and an unreachable host `ERROR_BAD_NETPATH`, after 42 s, all for the
  home and its parent alike. So a home is taken as gone only while the folder that should hold it
  could be looked at and is there; which homes then leave is in the
  [guide](guide.md#provider-homes).

### A process's home

A running Claude Code, Codex or Grok process names its home in `CLAUDE_CONFIG_DIR`, `CODEX_HOME` or
`GROK_HOME`, else uses the default home in its own home directory
(`crates/ttam-core/src/platform/mod.rs`). Codex uses the Rust `dirs` home: on Windows the profile
folder of the process's user, whatever `USERPROFILE` says. The 0.169.0 binary links
`SHGetKnownFolderPath`. How the variables are read is under [Process
environments](#process-environments), and a Cursor CLI process's folder under [The Cursor
home](#the-cursor-home).

## Claude Code

### Registrations and homes

- Claude root registrations require an exact native creation identity: `procStart` equals Linux
  start ticks, or on Windows the decimal process creation FILETIME (qualified 2026-11-13 against
  `GetProcessTimes` on live Claude Code 2.1.322/2.1.323).
- Claude Code 2.1.337 on macOS 27 (Apple silicon, observed 2026-12-07) writes `pidDomain`
  `darwin` and `procStart` as `ps -o lstart` text in UTC, to the second
  (`Mon Dec  7 01:15:48 2026`), on a machine whose time zone is an hour off UTC. A registration
  there matches its process by the whole seconds of the kernel's start time.
- A present `pidDomain` must name this operating system, machine ID or host, and PID namespace.
  Otherwise a single `--session-id` or `--resume` UUID in the live CLI's arguments is the documented
  fallback.
- Claude's Windows self-update renames the running image to `claude.exe.old.<ms>.<pid>`; such a
  process is still a CLI candidate.
- One Claude Code process incarnation belongs to exactly one home. A copy of a home followed by an
  in-process resume leaves the old session registered in the copy, which is why the session ID
  plays no part.
- Claude Code 2.1.325 (Windows, 2026-11-16) keeps its account file `.claude.json`, with the usage
  cache, inside a home selected with `CLAUDE_CONFIG_DIR`, and beside the default home
  (`~/.claude.json`), not in it. So `.claude.json` marks a sibling `~/.*claude*` as a home, while a
  copy of the default home, such as a backup, has none and is passed over.

### Registrations and transcripts

Claude Code 2.1.330:

- It registers a `--print` process in `sessions/<pid>.json` as it does an interactive one, also
  under `--no-session-persistence`: kind `interactive`, its exact `procStart`, and the entrypoint
  `sdk-cli` or one that its environment names, such as `t3-code` (Windows 11, 2026-11-23).
- The registration holds `idle` from the process's start, with `statusUpdatedAt` 5 to 7 ms before
  `startedAt`. A turn sets `busy`, with `statusUpdatedAt` at the moment the prompt arrived, and its
  end sets `idle` again, with the time of that end (Windows 11, 2026-11-23).
- When `/clear` gives a process another session, it merges only `sessionId` and `updatedAt` into the
  registration and keeps `status` and `statusUpdatedAt`. It writes the status again, with a fresh
  `statusUpdatedAt`, when a dialog opens or closes (read in its program text, 2026-11-24): `/cost`
  makes an idle session `waiting` and then `idle` with the later date (2.1.357, Windows 11,
  2026-12-24). Whether that date stays as it is while one dialog is open was not watched. The bell
  and the history rely on it to tell successive questions apart.
- While its status is `waiting` the registration's `waitingFor` names the cause: `permission prompt`
  for a Bash and a Write call that it asked about, `input needed` for its `AskUserQuestion` tool and
  `dialog open` for `/cost`. No other status had the field (2.1.357 with an invented server, Windows
  11, 2026-12-24). Its documentation of `claude agents --json`, read that day, also names `sandbox
  request` and `worker request`. TTAM takes the first for an approval, and a `worker request`, which
  the documentation does not explain, only for a wait.
- It writes a transcript's `user` record also for meta lines, local commands and their output, tool
  results and compaction summaries, so a `user` record shows no prompt.
- It writes an `api-request` record as a request of the main thread or a subagent starts, where its
  request recording is on, and its own messages and API-error placeholders as `assistant` records
  with the model `<synthetic>`.
- Such a placeholder ends a turn that an error ended. It has `isApiErrorMessage`, and in `error` its
  kind: `rate_limit` for a 429, `server_error` for a 500 or 529, `authentication_failed` for a 401
  and `unknown` for a 400. A limit of the plan is a `rate_limit` with `rate_limit_info` in its
  `apiErrorParams`. The registration goes back to `idle`, and the next prompt writes a `user` record
  (2.1.357 with an invented server, Windows 11, 2026-12-24). Its SDK's reference also names
  `billing_error` for a credit that is used up and `oauth_org_not_allowed`. After a limit of the plan
  it can open its `/rate-limit-options` menu on its own, which then writes the records of a command
  (public reports, not observed).
- A `!` command writes a `user` record that starts with `<bash-input>` and one that starts with
  `<bash-stdout>`. Then the model is asked and its answer or error follows, but not where
  `respondToBashCommands` is `false` (2.1.357 with an invented server, Windows 11, 2026-12-24).
- A process started with `--no-session-persistence` keeps no transcript; `/clear` is allowed in
  print mode with stream-json input, so such a process too can give itself another session (read in
  its program text, 2026-11-24).

A `--resume` shows nothing by itself: Claude Code may fail to load the conversation it names. Claude
Code appends to transcripts and does not rewrite them.

### Subagents

Claude Code 2.1.332 (Windows 11, 2026-11-30): a subagent's `subagents/agent-<id>.meta.json` has
`finished: true` from the moment the subagent ends a turn, also when it then waits for a
background command of its own. When that command reports and the subagent goes on, Claude Code
rewrites the file without `finished`, and sets it again at the next pause. While `finished` is
absent, the subagent's transcript gets a record per message and tool result. Every record in it
names the session and the subagent, whatever its `type` (2.1.358 with an invented server, Windows
11, 2026-12-24).

A session that a new process resumed can send a subagent of the earlier process on. Claude Code
2.1.358 then appended the message to the subagent's transcript and rewrote its metadata file without
`finished`. Resuming alone changed neither file, also not those of a subagent whose process was
killed at work (with an invented server, Windows 11, 2026-12-24).

### Workflow members

- Claude Code 2.1.323 (observed 2026-11-14) writes a run's summary only when the run ends:
  completed, or killed with unmatched starts and members in state `progress`. Journal records
  (`launched`, `started`, `result`) carry no timestamps.
- The workflow engine runs inside the Claude process, so a member that an earlier incarnation
  started is history, also after a resume.
- The creation instant comes from the native token, not sysinfo's whole seconds: a Windows FILETIME
  fixes it to the millisecond, and Linux start ticks plus the whole-second `/proc/stat` `btime`
  bound it to about one second.

### Context windows

- Claude context windows come from the session's status line export (see [Account
  usage](account-usage.md#claude-codes-status-line-export)), else from
  `crates/ttam-core/src/claude_models.rs`, which follows Anthropic's model table as cached on
  2026-11-03; the `[1m]` suffix means 1,000,000.
- Transcripts record the API model ID, never the `[1m]` alias, and SDK-hosted sessions never run a
  status line, so the table is the usual source there.
- Claude Code transcripts record no context window: none of three sessions' transcripts named the
  model's capacity (Windows, 2026-11-22; the Claude Code version was not recorded).
- Status line records name no account or home, so only the default Claude home uses them.

### Claude plan usage

Unless a line says otherwise, what follows was observed or read on Windows on 2026-11-23 with Claude
Code 2.1.330.

On Windows with Claude Code 2.1.354 (2026-12-22), after a personal subscription ended,
`oauthAccount` had a newer `profileFetchedAt` than the saved usage, `billingType` was `none`
and `planDisplayName` was absent. The organization type, rate limit tier and saved sign-in
still named the old paid plan.

#### The saved sign-in

- Claude Code keeps its sign-in in `.credentials.json` in its configuration directory, which is the
  home: `~/.claude/.credentials.json` for the default home, whose account file `~/.claude.json` lies
  beside it, and `<home>/.credentials.json` for a home that `CLAUDE_CONFIG_DIR` selects.
- The file is one object with `claudeAiOauth`: `accessToken` (not a JWT), `refreshToken`,
  `expiresAt` and `refreshTokenExpiresAt` in Unix milliseconds, `scopes`, `subscriptionType`,
  `subscriptionTypeSource` and `rateLimitTier`. Every Claude access token observed lived eight
  hours.
- On Windows Claude Code keeps the sign-in in Windows Credential Manager when
  `CLAUDE_CODE_FORCE_WINDOWS_CREDMAN` is `1` or the switch `tengu_windows_credman` is true in the
  feature flags it caches in its account file. On macOS it keeps it in the keychain
  ([the macOS keychain](#the-macos-keychain)).

#### Whose sign-in it is

- The token itself names no account. One credentials file observed also held `accountUuid` and
  `organizationUuid`; two others, saved the same day, held neither.
- Claude Code 2.1.330 asks whose a token is with `GET https://api.anthropic.com/api/oauth/profile`
  (read in its program text). For every account observed, `account.uuid` and `organization.uuid`
  equalled the account file's `oauthAccount` IDs, also where the credentials named neither.
- One account signs in to several organizations, and its plan, limits and resets are the
  organization's. So a Claude home's sign-in is the account together with the organization, and
  TTAM takes a usage answer only when its `anthropic-organization-id` header names the proven
  organization.

#### The usage service

- Claude Code asks `GET https://api.anthropic.com/api/oauth/usage` itself in several modes, among
  them `?cedar_ember=1&skip_spend=1`, and sends the beta `oauth-2025-04-20` with an OAuth token
  (read in its program text). It lets its client renew an expired token for that request.
- It asks only when the sign-in holds both the `user:inference` and the `user:profile` scope.
- Whether `skip_spend=1` keeps `extra_usage` was not observed, so TTAM asks without it.
- The answer's top level holds `five_hour` and `seven_day` (`utilization` a float, `resets_at` an
  RFC 3339 string; `five_hour` is `null` outside a five-hour window), further scoped and code-named
  windows, `extra_usage`, `limits[]`, `spend` and `cedar_ember`, the resets programme.
- Claude Code 2.1.329 (observed 2026-11-22) names a limit's period in `limits[].group` (`weekly`)
  and in its `kind` (`weekly_all` without a scope, `weekly_scoped` with a model scope).
- Claude Code 2.1.330 turns a `resets_at` in Unix seconds into an RFC 3339 string when it builds
  `model_scoped` from `limits[]` (read in its program text). TTAM reads both forms.

#### Usage resets

- An answer with `eligible` false and `ineligible_reason` `unavailable` is one the service could not
  give: 2.1.330 keeps nothing of it (read in its bundle), and TTAM takes it as a failed read.
- With TTAM's user agent, `cedar_ember` answered `eligible: false` with `ineligible_reason:
  "surface"` for every account observed (Claude Code 2.1.330, Windows, 2026-11-23 and 2026-11-24).
  Whether Claude Code's own client gets another answer was not tested.
- The saved answer in every account file observed on Windows on 2026-11-24 had `cedar_ember` `null`:
  it holds no resets, which only a request of TTAM's own reads.

#### Refusals

- Claude's usage service turns a request away with a 429 whose body is
  `{"error":{"type":"rate_limit_error",…}}` and whose `Retry-After` is `0`: once 0.3 s after
  another request with the same token.
- A request of TTAM's own succeeded when nothing had asked for that account for 96 to 115 s, and was
  refused when it came 60 s after its own successful request: the service allows less than one
  request a minute per account, whoever asks (Windows, 2026-11-24). So TTAM asks a Claude home
  itself every five minutes at most.

#### Claude Code's saved answer

- Claude Code 2.1.330 caches its usage answer in the account file as `cachedUsageUtilization` with
  `fetchedAtMs` and `accountUuid` and no organization.
- It answers a usage query from that saved reading, for the same account whichever organization.
  So another organization's figures of the same account can show as live for up to five minutes
  after a switch that TTAM did not witness.

#### Which account file Claude Code reads

- Claude Code 2.1.330 picks its account file once per run (read in its program text):
  `.claude.json` beside the default home or inside a home that `CLAUDE_CONFIG_DIR` names,
  `.claude-custom-oauth.json` under `CLAUDE_CODE_CUSTOM_OAUTH_URL`, or a legacy `.config.json` in
  the home.
- TTAM takes `.claude.json` when nothing in the home has that name or only a folder does, and
  `.config.json` when it is a non-empty file that the home lists under exactly that name. It does
  not work out the rest: there the home's sign-in is unknown.

#### Other ways Claude Code signs in

Claude Code 2.1.330 can sign in with something other than the home's `.credentials.json` (read in
its program text):

- a token, a key or an account handed over in its environment (also as a header in
  `ANTHROPIC_CUSTOM_HEADERS`) or on a file descriptor;
- another provider (Bedrock, Vertex, Foundry and others) or service address;
- a profile or a federation;
- its plain mode (`--bare`, `CLAUDE_CODE_SIMPLE`), which reads no saved login;
- another folder for its saved sign-in, a forced Windows Credential Manager, another sign-in address
  (under which its account file carries another name), or a host that manages its sign-in;
- on Linux, a token or a key from `/home/claude/.claude/remote/` when a file of it is there;
- a legacy `.config.json` in the home, which may be the account file it reads.

TTAM does not work out which sign-in it would use. Where a variable of one of those families is set
in TTAM's own environment, or one of those files is there or cannot be looked for, it reads no
sign-in and sends no request of its own. Claude Code is still asked, started without those
variables. A family goes by the start of its variables' names
(`crates/ttam-core/src/claude_sign_in.rs`), so that a variable Claude Code adds to it later is
covered, in any letter case, since Windows finds a variable under any case of its name.

The home's own `settings.json` can hand over the same things to the sessions in the home. TTAM
starts its own Claude Code with settings sources off. The public documentation (read 2026-12-13)
says:

- the file's `env` is applied at startup, over the shell's value, and again when the file changes; an
  empty string counts as unset when it picks a provider
  ([environment variables](https://code.claude.com/docs/en/env-vars));
- a cloud provider, `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_API_KEY`, an `apiKeyHelper` and
  `CLAUDE_CODE_OAUTH_TOKEN` come before the saved login, in that order; an interactive session asks
  once whether to use an `ANTHROPIC_API_KEY`
  ([authentication](https://code.claude.com/docs/en/authentication));
- `ANTHROPIC_BASE_URL` alone leaves the login in use and its limits in force
  ([gateways](https://code.claude.com/docs/en/llm-gateway)).

Observed with Claude Code 2.1.346 (Windows, 2026-12-13): in an empty home whose `settings.json` sets
only `ANTHROPIC_BASE_URL` and `ANTHROPIC_AUTH_TOKEN`, `claude --print` sent every
`POST /v1/messages` to that address with `Authorization: Bearer` and that token, and no
`x-api-key`. Not observed: a home that also holds a saved sign-in, an `apiKeyHelper`, and either on
macOS or Linux.

So TTAM shows no account for a home whose `settings.json` sets a variable of one of those families
or an `apiKeyHelper`: the saved account's plan and figures may be about an account nothing there
uses. It says "may", since an address can pass the saved login through, which the file does not
tell.

## Codex

- Codex 0.167 uses indexed SQLite history. A per-thread writer lock resource can remain owned after
  a turn completes. Load state comes from exact process ownership; latest turn state comes from
  `thread_turns`.
- Spawn edge `open`, file existence, mtime and history rows alone do not prove liveness.
- Current native schemas have no inspected passive approval-state column, so an in-progress turn is
  not proof that no approval is pending.
- Codex 0.171.0 (Windows 11, 2026-11-23), started with no prompt, held its new thread's writer lock
  for 20 s while the state database had no row for the thread, the turn history no turn and the
  sessions folder no rollout. A thread with a prompt has all three.
- A turn that an error ended is `failed` in `thread_turns`, and `codexErrorInfo` in its `error_json`
  names the error: `usageLimitExceeded`, `internalServerError` for a 500, or
  `responseTooManyFailedAttempts` with the `httpStatusCode` 429 (0.179.0 with an invented server,
  Windows 11, 2026-12-24). A failed connection is `httpConnectionFailed` with its status. The names
  of the spend limits, `rateLimitExceeded`, `serverOverloaded` and `unauthorized` are from the
  public source of that version.
- Its `threads.has_user_event` was 0 on a thread that had a first user message and a turn, so it is
  not read.
- Codex 0.174.0 on macOS 27 (Apple silicon, 2026-12-07): the `codex exec` process holds its
  thread's writer lock and its rollout open, as on Linux. Its helper `codex-code-mode-host` holds
  neither.
- On Linux Codex asks the kernel to send SIGTERM to the process of a shell tool's command when
  Codex dies (`PR_SET_PDEATHSIG` in `codex-rs/core/src/spawn.rs`, read in its source on
  2026-12-07). That process can ignore it, and the processes it starts get nothing. macOS has no
  such request, so there a command that runs when Codex is ended goes on until it finishes or its
  output pipe breaks.

### Rollouts and context

- The native tables hold no token counters. Paginated rollouts (observed on 0.150 to 0.167.2) still
  append a `token_count` per model call, but a rollout can stop updating. So the rollout tail may
  supply context only when its measurement is at or after the latest persisted turn start.
- Codex only adds to the rollout of a running thread, so TTAM reads on where it stopped. Codex's
  source at `rust-v0.180.0` (read 2026-12-24) opens the file for append, also to go on with an older
  thread, and compresses only a cold one whose writer lock it can take.
- Context (`last_token_usage.total_tokens`), capacity (`model_context_window`) and the cumulative
  output behind the output delta all come from that one newest `token_count`.
- A rollout's identity is `session_meta.payload.id`, the thread. Since 0.150 the payload also
  carries `session_id`, the root session, which for a subagent is its parent.

### Plan usage and homes

- Codex reports `primary` and `secondary` windows per rate-limit bucket. Without
  `windowDurationMins`, T3 Code (read at `755de001f2`, 2026-11-21) takes `primary` for the
  five-hour window, or the month on the Free and Go plans, and `secondary` for the week. TTAM
  follows that rule where the reply or record names the plan. No Free or Go account was at hand to
  observe it.
- Codex 0.169.0 (Windows, 2026-11-16) keeps `config.toml`, `installation_id`, `sessions/` and its
  state databases in its home. A sibling `~/.*codex*` is a home when it holds `config.toml`,
  `installation_id` or `sessions/`.
- Codex 0.171.0 (Windows) can keep its sign-in in the OS keyring instead of `auth.json`
  (`cli_auth_credentials_store`), so a home without `auth.json` does not name its account: an
  account switch in the keyring is not seen.

## Antigravity

Unless a line says otherwise, what follows was observed with agy 1.5.14 on Windows 11 on 2026-11-22.

### Conversations and the processes that hold them

agy keeps each conversation in `conversations/<id>.db`, a SQLite database in WAL mode. The process
that runs a conversation holds its database open while the conversation is loaded: the CLI, `agy
acp` for each session it serves (whose ACP session ID is the conversation ID), and with
`--process-per-session` the session's worker.

- About 30 seconds after a conversation's last step, also for one that never had a prompt, agy
  checkpoints the database, closes it and removes its `-wal` and `-shm`, while the process runs on.
- The CLI holds `presence/<id>.lock` from its start until it exits, also while the conversation is
  not loaded. ACP writes no presence lock, so an idle ACP session leaves nothing that ties it to its
  process.
- A forced stop of a loaded conversation leaves its `-wal`, its `-shm`, its lock file and a RUNNING
  summary row with `killed` 0; none of them is evidence.
- Every agy process, `agy models` too, holds `conversation_summaries.db` while it works and lets it
  go when idle, so it ties no process to a conversation.
- The ACP client's name from `initialize` is recorded nowhere, so an ACP session's surface comes
  from the executable name of the process that started its server, where that is proven. Linux
  gives a process whose parent exits another parent, a subreaper or PID 1, and records the first one
  nowhere, so there the surface is always `acp`.
- agy 1.5.25 on macOS 27 (Apple silicon, 2026-12-07), the CLI in print mode with one shell tool
  call: the process is `~/.local/bin/agy` itself, with the home `~/.gemini/antigravity-cli`. It held
  `conversations/<id>.db` with its `-wal` and `-shm`, and `presence/<id>.lock`, as on Windows. It
  ran the command as a background task of its own; while that ran the database was let go and the
  lock held on until the process exited, which left the lock file on disk.

### State, transcript and context

- An agy turn showed this order: the newest row of `steps` by `idx` changes first, and the summary's
  `status` follows within about a second.
- `CASCADE_RUN_STATUS_IDLE` with `not_fully_idle` 1 came for three seconds between two model calls
  of the turn and is working; with `not_fully_idle` 0 it is idle.
- The transcript `brain/<id>/.system_generated/logs/transcript.jsonl` has one record per step. A
  tool step is written there as `GENERIC`, and its status changes only when a later step is
  written, so the transcript does not give the state.
- Context is the newest planner response's `input_tokens` plus `cache_read_tokens`: input excludes
  the cached part (inferred). No source names a context window for the model IDs the CLI records.
- A subagent has a conversation of its own, whose summary names its parent in
  `parent_conversation_id`. The parent's process held the subagent's database and no presence lock
  for it (agy 1.6.4 in print mode, Windows 11, 2026-12-24).

### Antigravity plan usage

- `agy -p=/usage` answers without a turn today, but a slash command the CLI does not know is sent to
  the model as a prompt, a real turn (agy 1.5.14, Windows, 2026-11-22). So
  TTAM never asks Antigravity's usage through `agy -p`.
- The default home keeps its sign-in in the Credential Manager generic credential
  `gemini:antigravity`, plain JSON with `token`, `auth_method` and `id_token_email`. A home a host
  passes as `--gemini-dir <profile> --app-data-dir <dir>` keeps the same JSON in
  `<profile>/<dir>/antigravity-oauth-token`, and the default home keeps it in its own
  `antigravity-oauth-token` when the CLI believes it runs over SSH. On Linux the keyring is the
  Secret Service, which is not read. On macOS it is the login keychain: signed in, the default home
  held no `antigravity-oauth-token` (agy 1.5.25, macOS 27 on Apple silicon, 2026-12-07).
- The access token lives an hour, and any agy launch that signs in renews it, `agy models` among
  them, without a model turn. With agy 1.5.15 on Windows (2026-11), `agy models` signed out ended in
  0.6 seconds with exit code 1 and opened no browser.
- `POST https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary` with the body
  `{}` is agy's own route. Google answers 403 to a user agent without the word `antigravity`, and
  the Gemini groups come only with the product token `antigravity/hub/<version>` (2.24.0, the
  version T3 Code sends).
- A personal sign-in is metered on the daily host; `cloudcode-pa.googleapis.com` answered it with
  every bucket unused. T3 Code asks `cloudcode-pa.googleapis.com` for a business sign-in, and so
  does TTAM; none was at hand.
- An unused bucket has no `resetTime`, or one exactly one window after the request, which moves with
  every request and is not shown.

## Cursor CLI

Unless a line says otherwise, what follows was observed with the Cursor CLI 2026.11.22-e9042b2 on
Windows 11 on 2026-11-22 and 2026-11-23. "Read in the bundle" marks what was read in the CLI's
program rather than seen. No Cursor CLI was observed on Linux.

### Processes and chats

- The CLI runs as the Node of its version folder,
  `<install>/cursor-agent/versions/<version>/node.exe index.js`. Of its subcommands (read in its
  bundle) `agent`, `ls` and `resume` run a chat, and `worker-server`, `acp`, `status`, `about`,
  `create-chat`, `mcp` and the others do not.
- A chat lives in `chats/<bucket>/<id>/`, the bucket being the MD5 of the working directory in hex,
  with `meta.json`, `prompt_history.json`, and `store.db` from the first prompt on. The interactive
  CLI writes the folder and its `meta.json` about three seconds after it starts, before any prompt.
- `store.db` is SQLite in WAL mode. The CLI's process holds it open from a new chat's first prompt,
  and a resumed chat's from 1.3 to 2.3 s after the CLI starts, until it exits, also while the chat
  is idle and while a tool call runs or waits.
- A forced stop during a tool call left the `-wal` and the `-shm`, which no process held then. A
  chat resumed after a forced stop opens the `-wal` and `-shm` that stayed, so its folder need not
  change.
- The CLI 2026.12.04-3564be9 on macOS 27 (Apple silicon, 2026-12-07), in print mode with one shell
  tool call: `~/.local/bin/cursor-agent` links to the version folder's Bash script, which runs the
  folder's `node` with `index.js`, its own path as the first argument, and two Node options before
  the script. The chat lived in `~/.cursor/chats/<bucket>/<id>/`, the bucket the MD5 of the working
  directory as the process saw it (`/private/tmp/...` for a folder under `/tmp`), with `meta.json`
  and `store.db` and no `prompt_history.json`. The process held `store.db`, its `-wal` and its
  `-shm` from the prompt until it exited, which removed the `-wal` and the `-shm`. Its
  `worker-server` child held no chat file. The worker's socket sits in a `projects/` folder whose
  name is cut short and ends in a number, beside the full-named one with the transcript, since a
  socket's path has at most 104 bytes on macOS (inferred).

### The root and the transcript

- Row `0` of `meta` is hex-encoded JSON that names the chat's newest root blob (`latestRootBlobId`),
  a protobuf message; `crates/ttam-core/src/providers/cursor/store.rs` gives its fields.
- The transcript is `projects/<folder>/agent-transcripts/<id>/<id>.jsonl`, the folder being the
  working directory with each character that is not an ASCII letter or digit a `-`, runs of them one
  and none at either end (`workspace-paths.js` in the bundle). It carries no model or token count,
  and no time but the prompt's, to the minute.
- At the next turn's first write of the root the CLI rewrites the whole transcript in place, in 1 MB
  pieces, not through a rename (read in the bundle), so a reader can meet a partial file.

### Why a Cursor row is idle or unknown, never working

Observed with the CLI 2026.12.15-99da7c2 on Windows 11 on 2026-12-23, in print mode and
interactive, with answers, a shell tool call, an approval wait and Ctrl+C:

- The root's field 52 is the record of a run: its status in field 2, its start in field 3 and its
  end in field 4. The statuses are 1 running, 2 completed, 3 failed and 4 interrupted (read in the
  bundle; 1 and 2 seen). The CLI 2026.11.22 wrote no such record in any root observed, so its chats
  stay unknown.
- When a turn ends, the CLI writes a root that says completed, with the end, and stores nothing
  after it. That proves the chat idle.
- The CLI stores a prompt as a blob 0.6 to 0.9 s after it is sent, without moving the root, whose
  record still says that the turn before it has ended. So a root with a newer blob proves nothing.
  A prompt sent twice is a newer blob too, since the CLI replaces the row (read in the bundle).
- It moves the root only when a tool call starts, when its result arrives and when the turn ends,
  never while the model streams. So a turn that only answers writes its record as it ends.
- Ctrl+C while a shell command runs ends the command and the turn and writes nothing: the record
  says running and the pending tool call stays in field 4, also after the CLI has exited. An
  approval wait leaves the same root as the command that runs after it. So a record that says
  running does not prove work.
- An approval wait starts no child and uses no more CPU than an idle chat, like a tool that runs
  inside the CLI, such as a read or an edit (2026.11.22).
- File times tell neither which turn changed nor who wrote it: a checkpoint rewrites the database
  with the same root, and every process that holds the store writes it (2026.11.22).

Nothing the CLI writes counts output over a turn, so a Cursor row has no output since start. Its
last activity is known only while it is idle: the end of its newest turn.

### The Cursor home

- The Cursor CLI 2026.11.22 (observed 2026-11-23) keeps `cli-config.json`, `chats/` and
  `agent-cli-state.json` in `~/.cursor`, which the Cursor IDE uses too. So `~/.cursor` is a home
  only when it holds `cli-config.json` or `chats/`.
- The CLI keeps its chats in `$CURSOR_CONFIG_DIR`, else in `cursor` beneath `$XDG_CONFIG_HOME`, else
  in `~/.cursor`, and its transcripts in `$CURSOR_DATA_DIR`, else in `~/.cursor` (read in the
  bundle).
- The Cursor IDE keeps its composers as rows of a database that its main process holds for all of
  its windows, so nothing ties a live process to one composer.

### Cursor plan usage

Observed on Windows on 2026-11-22 with CLI 2026.11.19 and 2026.11.22.

- The CLI keeps one sign-in per user, outside the directory `CURSOR_CONFIG_DIR` moves:
  `%APPDATA%\Cursor\auth.json` on Windows and, read in its bundle,
  `$XDG_CONFIG_HOME/cursor/auth.json` or `~/.config/cursor/auth.json` elsewhere.
- On its first run 2026.11.22 moved the tokens into `auth.dpapi` beside it, `{version: 1, dpapi:
  <base64>}` decrypted with `CryptUnprotectData` for the current user and no entropy, and left
  `auth.json` as `{"storedIn":"os-secret-store"}`.
- The access token is a JWT whose claims hold `sub`, which names the account, and `exp`.
- `POST https://api2.cursor.sh/aiserver.v1.DashboardService/GetCurrentPeriodUsage` with the body
  `{}`, `Content-Type: application/json` and `connect-protocol-version: 1` answered 200. The answer
  gives `billingCycleStart` and `billingCycleEnd` as decimal strings of Unix milliseconds, and
  `planUsage` with `totalPercentUsed`, `autoPercentUsed` and `apiPercentUsed`.

#### Where the CLI reads its sign-in

The Cursor CLI 2026.11.22 reads its sign-in in this order (read in its bundle, the `cli-credentials`
module and `credential-manager.ts`, on 2026-11-23):

1. `AGENT_CLI_CREDENTIAL_STORE=memory` keeps it in the process alone, and
   `AGENT_CLI_CREDENTIAL_STORE=file` in `auth.json` alone. On macOS any other value keeps it in the
   Keychain alone, with no file.
2. Otherwise `auth.json` comes first when it holds a credential: a non-empty `accessToken`,
   `refreshToken` or `apiKey`, or `bedrockCredentials` whose `accessKey` and `secretKey` are both
   strings and not both empty. A file that is not a JSON object counts as none.
3. Then `"signedOut": true` in it means signed out, whatever the store holds.
4. Then the store: on Windows the Credential Manager when `CURSOR_CLI_WINDOWS_CREDENTIAL_MANAGER` is
   `1`, and `auth.dpapi` otherwise; on Linux the Secret Service through `secret-tool`, when its
   environment has a session bus and `DISPLAY` or `WAYLAND_DISPLAY`, and none without them. The
   `storedIn` marker plays no part in this, and a store that fails to read counts as empty.

TTAM follows that order and reads only `auth.json` and `auth.dpapi`. It cannot tell whether the CLI
has a session bus and a display, so on Linux a sign-in that is not in `auth.json` is not read and
its state is unknown.

## Grok

Unless a line says otherwise, what follows was observed with the Grok CLI 1.0.92 on Windows 11: the
sessions in 2026-11 with a free account, TUI and `agent stdio` (ACP) sessions driven by hand, on
2026-11-28 the folders of five single-turn ACP sessions that T3 Code started in its worktrees, and
the same day a live T3 Code session with tool calls. No Grok CLI was observed on Linux, where TTAM
reads `/proc/<pid>/fd` as for the other providers.

### Processes and sessions

- One `grok.exe` runs per TUI window, and one for `grok agent stdio`. Its children are each
  configured MCP server, a `git` refresh of the plugin marketplace at start, and one PowerShell per
  shell tool call. A forced stop of `grok.exe` ended every child within 0.4 s. No leader, daemon,
  socket or PID file runs by default.
- The CLI installs `grok.exe` and `agent.exe`, the same program, in `~/.grok/bin`. The Cursor CLI
  installs an `agent` too, which runs as Node, so TTAM takes an `agent` for Grok's only in a
  `.grok/bin` folder.
- A session lives in `sessions/<folder>/<id>/`, the folder being the URL-encoded working directory
  (a `.cwd` file holds it when the name would pass 255 bytes) and the ID a UUIDv7. Beside the
  folders `sessions/` holds `session_search.sqlite`, and each folder a `prompt_history.jsonl`.
- The session folder and its `events.jsonl` exist within 0.5 s of the process start, before any
  prompt, except in a folder with project configuration, where the trust prompt comes first and
  they appear only after the answer. `updates.jsonl` appears at the first prompt.
- A process holds `events.jsonl` open from the session's creation to its exit, in every phase, TUI
  and ACP alike, and lets it go within 0.4 s of every kind of exit: `/quit`, a closed console and
  a forced stop. One process holds several after `/new`. Every Grok process holds
  `logs/unified.jsonl` and `logs/mcp/<server>.stderr.log` for its whole life, a
  `memtrace/<start-unix-s>-<pid>.jsonl` from about 30 s after start, and
  `<id>/terminal/call-<id>-<n>.log` while that shell tool runs. Every other session file is written
  and closed.
- A process that holds no `events.jsonl` is a short command (`models`, `usage`, `sessions`, a
  host's poll) or a TUI at the trust prompt.
- T3 Code starts `grok agent --always-approve stdio` and ended that process once the thread's
  turn completed (2026-11-28).
- A subagent is a session of its own, in the same process: a folder beside its session's, whose
  `events.jsonl` the process holds from the subagent's start until it ends, also when the turn that
  started it is over. Its `summary.json` has `session_kind: "subagent"` and names no parent. The
  parent's folder has `subagents/<id>/meta.json`, with `parent_session_id`, `child_session_id`,
  `subagent_type`, `description`, `status` and the whole `prompt`, 0.1 s before the subagent's own
  folder. A subagent of a subagent is recorded there too, with the same parent (Grok CLI 1.0.116,
  Windows, 2026-12-24, `grok -p` and the TUI; two in parallel, one in the background, and one that
  started another).
- `active_sessions.json` lists `{session_id, pid, cwd, opened_at}`. Only the TUI writes it, without
  the process's start time, and a forced stop or a closed console leaves the row until the next TUI
  launch rewrites the file. The ACP sessions T3 Code started left no row.
- Grok CLI 1.0.104 on macOS 27 (Apple silicon, 2026-12-07), headless `grok -p` with one shell tool
  call: `~/.grok/bin/grok` and `agent` link to `~/.grok/downloads/grok-macos-aarch64`, and the scan
  knows the process by the link it was started by. As on Windows it held the session's
  `events.jsonl` from start to exit, beside `logs/unified.jsonl`, `logs/mcp/<server>.stderr.log`,
  `memtrace/<start-unix-s>-<pid>.jsonl` and the tool's `terminal/call-<id>-<n>.log`. The session
  folder is named after the working directory as the process saw it (`/private/tmp/...`), and
  `signals.json` came at the end of the turn. A headless run writes no row in
  `active_sessions.json`.

### State, model and context

- `events.jsonl` is written in real time. `phase_changed` repeats for every streamed chunk, from
  about 30 to 90 lines for a short turn, so TTAM reads its last 64 KiB.
- Before a prompt it holds only `mcp_*` events. A turn writes `turn_started` (with `model_id`,
  `turn_number` and `session_relationship`, `primary` in every session seen), `loop_started`,
  `phase_changed` to `waiting_for_model`, `first_token`, `phase_changed` to `streaming_reasoning`
  and `streaming_text`, and ends with `turn_ended {outcome: "completed"}`. In the T3 Code sessions
  the MCP servers' `mcp_*` events came between `turn_started` and the first token.
- An approval wait is `tool_started`, `phase_changed` to `permission_prompt` and
  `permission_requested` with no `permission_resolved`; the tool then runs after
  `permission_resolved {decision, wait_ms}` and `phase_changed` to `tool_execution`, with a shell
  child. A call that needs no approval, as every call of an `--always-approve` session in T3 Code,
  writes `permission_requested` and `permission_resolved` in the same millisecond, with `wait_ms`
  0. A tool writes `tool_started`, with its `tool_name` in Grok CLI 1.0.116 (Windows, 2026-12-24),
  and `tool_completed`, and the turn ends with `turn_ended`. Grok applies the Claude Code permission
  rules in `~/.claude/settings.json` and a project's `.claude/settings.local.json`, so whether a
  call waits depends on those rules.
- No session-end event is written: after `/quit` the tail ends with `turn_ended`, and after a forced
  stop mid-tool it stays at `tool_execution`. So an events file proves no live session, and a turn
  event from before its holder started is a process's before it.
- `updates.jsonl`, the ACP stream, is no state source: it is written in bursts up to 7 s late, and
  its tool status is `Pending` both for an approval wait and for a call allowed without one.
- `summary.json` has no state field. It holds `info.cwd`, `current_model_id`, `reasoning_effort`,
  `created_at` and, after the first turn, `generated_title`. The T3 Code sessions' `request_id` was
  the client's prompt ID.
- `signals.json` is written at the end of each turn, with `turnCount`, `contextTokensUsed`,
  `contextWindowTokens` and `contextWindowUsage` (a whole percent). Before the first turn there is
  none, so the context and its window are unknown: the model catalog's default window is not the
  session's recorded choice. `usage.json` holds the cumulative usage, which is never the context.
- What tells the TUI from ACP is only the command line (`grok` against `grok agent stdio`) and the
  parent process; nothing on disk does.

### Grok plan usage

What follows was observed on 2026-11-22 with a free account.

- The CLI keeps `auth.json`, `config.toml`, `sessions/`, `logs/` and its own `bin/` in `~/.grok`,
  and its documentation says `GROK_HOME` moves that directory. A sibling `~/.*grok*` is a home when
  it holds `auth.json`, `config.toml` or `sessions/`.
- `auth.json` is one object that holds each login under its scope, the issuer and the CLI's OAuth
  client ID joined by `::`. The CLI's own login is
  `https://auth.x.ai::b1a00492-073a-47ea-816f-4c329264a828`.
- Its fields include `key` (the access token, a JWT), `expires_at`, `auth_mode` (`oidc`), `user_id`,
  which equals the token's `sub`, `principal_type`, `principal_id` and `team_id`.
- The documentation tells a personal login, a user's login on a shared team and an organization's
  login apart, so TTAM takes a login's account to be its user within its team and principal. Which
  claims the token carries besides `sub` and `exp` was not recorded.
- `grok usage --json` refuses on this install, without a request: its help says the plan's usage
  needs Grok's background service.
- `GET https://cli-chat-proxy.grok.com/v1/billing?format=credits` with the bearer token and `Accept:
  application/json` answered 200 to a user agent that names neither Grok nor its CLI. The CLI
  fetches the same billing answer itself when a session starts and after each turn.
- The first request answered 503 after 5.2 seconds with a body that named a failed billing snapshot;
  the next ones answered.
- The answer is `config` with `currentPeriod` (`type` `USAGE_PERIOD_TYPE_WEEKLY`, `start` and `end`
  in RFC 3339), `creditUsagePercent` and `productUsage[]`. Before its first turn the answer left out
  `creditUsagePercent` and `productUsage`, as protobuf's JSON leaves out a zero.

#### Other ways the Grok CLI signs in

The Grok CLI 1.0.92's documentation (`~/.grok/docs/user-guide`, read on 2026-11-23) names the
settings that make the CLI sign in with something else than the default saved xAI login, and while
one applies TTAM does not read the login:

- Variables of four families: `GROK_AUTH` and every `GROK_AUTH_*`, every `GROK_OIDC_*`, every
  `GROK_OAUTH2_*`, and every `GROK_FORCE_LOGIN_*`. TTAM goes by the family, so a variable the CLI
  adds to one later counts too.
- The tables `[auth]` and `[grok_com_config]`, its alias, of the configuration files
  `config.toml`, `managed_config.toml` and `requirements.toml` of the home, and on Unix
  `/etc/grok/managed_config.toml` and `/etc/grok/requirements.toml`.
- `CURSOR_API_KEY`, the key of a session that signs in through Cursor without a Grok login.

`XAI_API_KEY` plays no part: the session token wins over it.

## T3 Code

T3 Code is a host, not a provider: its threads run Claude Code, Codex and other agents, whose
sessions show as they do anywhere, with the surface `t3-code`. Observed on Windows 11 on
2026-11-28 with the T3 Code desktop app 0.1.13 (`desktop-last-started-version` in
`~/.t3/userdata`):

- Its server is a process of the app's own executable, `T3 Code (Beta).exe`, and the parent of each
  `claude.exe` it runs for a thread. `server-runtime.json` names the same PID. It starts Codex's
  app server through a shell: `codex.exe` under `node.exe` under `cmd.exe` under the server.
- On macOS 27 (Apple silicon, T3 Code 0.1.14, 2026-12-07) the server is a process of the app
  bundle's executable, `T3 Code (Beta)` in `Contents/MacOS`, and the direct parent of each `claude`
  it runs for a thread, with no shell between them. A registration of such a session carries
  `entrypoint` `t3-code` and a `name` equal to the thread's title in T3 Code's state (three
  threads), so the row is named after the thread. No thread waited for its delegates on that
  machine while it was observed.
- When a thread's turn ends, T3 Code ends the thread's provider process after 120 seconds idle
  (`ProviderSessionManager.releaseIfStillIdle` in its server log), also while delegate threads it
  started still run. It starts a new process for the thread's next turn, which resumes the same
  Claude session ID.
- Its state is `~/.t3/userdata/statev2.sqlite`, in WAL mode, about 6 GB, with a 128 MiB `-wal`.
  The `orchestration_v2_projection_*` tables say what TTAM needs:
  - `threads`: `archived_at` and `deleted_at` are null while a thread is open;
    `active_provider_thread_id` names its provider thread.
  - `provider_threads`: `payload_json` `$.nativeThreadRef` holds the `driver` (`claudeAgent`,
    `codex`, `antigravity`, `cursor`) and the `nativeId`, the Claude session or Codex thread ID. It
    stayed the same across the process restarts of a thread.
  - `subagents`: one row per delegate a thread started with `origin` `app_owned`, its `thread_id`
    the lead and `child_thread_id` the delegate's thread; `status` is `running` until it finishes.
  - `runs`: one row per turn; a turn that is not finished is `queued`, `preparing`, `starting`,
    `running` or `waiting`, and the partial index `orchestration_v2_projection_runs_recovery_idx`
    holds just those.
- When a delegate finishes, its lead's next run is requested within 0.6 seconds (17 delegates of
  three threads), well before the lead's new process shows. So a lead whose own run is unfinished
  stays paused in that window.
- Neither the provider session's `status` (`ready` or `stopped`) nor a `running` delegate proves a
  live process: rows from earlier days still said `ready` and `running` for delegates whose
  processes had long ended. So TTAM counts a delegate only while it has a row of its own.
- From the unfinished runs, the query that joins those tables by key and index read the live
  database in about 2 ms (release build, Windows 11). It never reads the event, message or turn
  item tables, which hold nearly all of its size.
- While its threads worked, 3 of 62 passes five seconds apart saw the database change during both
  attempts of a read, two of them in a row. So a failed read keeps the last answer for a while
  instead of ending a waiting thread's row at once.

## Plan usage across providers

### Several reports of one limit

Where several records of one sign-in report one limit, such as Claude Code's saved answer and the
status line files, or several Codex rollout records, the newest report is shown. Choosing between
the reports by share or by an inferred cycle needs rules that the common case does not. So a newer
report that is partial can show a lower share than an earlier, fuller one.

### Sign-in checks

A sign-in check reads a saved sign-in file again only when its stamp changed, which includes when
it last changed (`ctime` on Unix, `ChangeTime` on Windows).

- The change time moves with the system clock's tick. On Windows 11 that tick follows the timer
  resolution in use, which other programs change, and is about 15.6 ms at the default resolution.
  With a finer resolution set, the change time of back-to-back NTFS writes in place moved in steps
  from under a millisecond up (measured 2026-11-23). The tick on Linux was not measured.
- So a rewrite in place within one step of the change before it, with size and write time kept, is
  not seen by the check.

## Platforms

### Who holds a file

On Windows the kernel lists the processes that hold a file open (`NtQueryInformationFile` with
`FileProcessIdsUsingFileInformation`), asked through a handle with attribute access only and full
sharing (Windows 11 build 26300, NTFS, observed 2026-11-22):

- Such a handle never makes another open fail with a sharing violation, an exclusive one included.
- It does keep the file object alive: a delete through the classic disposition
  (`FileDispositionInfo`) stays pending while the query's handle is open, and re-creating the path
  fails with access denied until that handle closes. `DeleteFileW` and the POSIX disposition
  (`FileDispositionInfoEx`) remove the name at once.
- A query costs 15 to 20 ms of kernel time per file, held or not, and grows with the number of
  processes.

On Linux TTAM matches a descriptor in `/proc` to a file by device and inode, since a process in
another mount namespace, such as a container, can hold another file at the same path.

On macOS TTAM lists a process's descriptors (`proc_pidinfo` with `PROC_PIDLISTFDS`) and asks each
file descriptor for its path, device and inode in one answer (`proc_pidfdinfo` with
`PROC_PIDFDVNODEPATHINFO`), and matches them as on Linux. macOS 27 answers these, and the process's BSD and task records, for
the user's own processes only: each gives `EPERM` for another user's process, root's `launchd`
among them (2026-12-07).

On Linux and macOS sysinfo 0.40.1 lists no process when it cannot read the process table, and says
so in no other way, so an inventory that does not list TTAM's own process failed.

### The macOS keychain

Observed on macOS 27 (Apple silicon) on 2026-12-07, from the items' attributes and access
lists alone, no secret read:

- Claude Code 2.1.337 keeps a generic password with the service `Claude Code-credentials` for the
  default home, and `Claude Code-credentials-` with the first 8 hex digits of the SHA-256 of the
  NFC form of `CLAUDE_CONFIG_DIR` for another, and the account `USER`, or `claude-code-user` when
  the name holds other characters than letters, digits, `.`, `_` and `-`. It holds what
  `.credentials.json` holds elsewhere. Parts of a large sign-in move to `<service>-overflow-a` and
  `-b`, sealed with a key; `claudeAiOauth` moves only for a grant scoped to an organization. None
  existed there.
- agy 1.5.25 keeps the default home's sign-in through go-keyring: service `gemini`, account
  `antigravity`, the JSON behind `go-keyring-base64:`.
- The Cursor CLI 2026.12.04 keeps each token as itself: `cursor-access-token`,
  `cursor-refresh-token` and others, account `cursor-user`.
- Each app writes and reads its item through `/usr/bin/security`, and each item's access list lets
  that tool alone decrypt it (partition `apple-tool:`), so the tool reads it without a dialog
  while the keychain is unlocked. It has no mode that fails instead of asking: at the Mac's
  screen, a locked keychain or an item that wants confirmation can show a dialog, and ending the tool
  does not take the dialog back.
- Not observed with TTAM; Apple's documented behaviour, as of 2026-12-08: an SSH login neither
  locks nor unlocks the keychain. A process in an SSH session without access to the screen cannot
  present an unlock dialog, so a read of a locked keychain fails there and nothing appears on the
  screen. A keychain that is already unlocked answers there, for an item whose access list lets
  the tool read it without confirmation.
- `find-generic-password` searches the user's whole search list when it cannot open the keychain
  it is given. With `-g` it prints the attributes, the first line
  `keychain: "<resolved path>"` naming where it found the item, and the secret apart on standard
  error: `password: "<secret>"` when every byte is printable, a backslash not being one, else
  `password: 0x<HEX>  "<escaped>"`, and `password: ` when empty. The path takes the same two
  forms: a folder that is not ASCII prints it in hex (seen on macOS 27.2). Its exit code is the low byte
  of the error: 44 for no such item, also for a keychain file that is not there, 36 for a locked
  keychain or no interaction allowed, 51 for a failed authorization and 128 for a dialog
  cancelled.
- `security create-keychain` does not add the new file to the search list, so a test can keep its
  own keychain without touching the user's.

### Process environments

Qualified 2026-11-16 with Claude Code 2.1.325 and Codex 0.169.0 hosted by T3 Code, Windows 11, and
with spawned test processes on Windows and Linux (WSL):

- **Linux.** `/proc/<pid>/environ` is the environment at exec. It is empty while the process is
  still inside exec, and a process read between fork and exec reports its parent's environment.
- **Windows.** The current environment block is copied out of the process's memory through its PEB
  (`PROCESS_QUERY_LIMITED_INFORMATION` and `PROCESS_VM_READ`). The process can replace or edit the
  block while it is copied, so a copy counts only when two copies agree.
- The profile folder comes from the process's token (`GetUserProfileDirectoryW`).
- **macOS.** `sysctl` with `KERN_PROCARGS2` gives the argument count, the path the process was
  started by, padding, the arguments, the environment at exec, and then strings of the kernel's
  own such as `executable_path=`. For a system program (`/bin/sh`, `/bin/sleep`) the answer ends
  with the arguments, also when the program was started with an environment (macOS 27,
  2026-12-07; macOS 15 gives the environment), so a missing environment is unknown, not empty. Another user's process is refused
  (`EINVAL`).

### Command lines and CPU time

- On macOS 27 (Apple silicon, 2026-12-07) `proc_pidpath` names a program with several hard links
  by whichever of its names any process looked up last, not the one it was started through, so an
  agent started through a hard link can read under its other name.
- sysinfo 0.40.1 drops empty arguments on Linux and keeps an earlier list when a read gives none, so
  TTAM reads an agy, a native codex or a Cursor CLI process's arguments itself from
  `/proc/<pid>/cmdline`, and takes them only when a second read gives the same list.
- On Windows TTAM takes the process list from `NtQuerySystemInformation` with
  `SystemProcessInformation`, which gives each process's name, parent PID, creation time and working
  set. The headers call the parent and the creation time reserved; a test holds them to the
  documented calls. Windows 11 build 26300 leaves 368 bytes that no header describes between the
  threads of each entry and its name (2026-12-23), so spare room in an entry says nothing about the
  list. sysinfo 0.40.1 takes a Toolhelp snapshot of every process for each refresh, also
  for a few PIDs (read in its source), and one snapshot costs more than this list.
- sysinfo 0.40.1 on macOS names a process after the file name of the path it was started by,
  from `KERN_PROCARGS2`: `claude` for Claude Code's launcher link, `codex`, `T3 Code (Beta)`. The
  kernel's 16-byte name plays no part. It drops empty arguments there too, so TTAM reads the
  arguments of the same processes as on Linux itself.
- macOS counts CPU time in Mach absolute time units: 125/3 ns each on Apple silicon
  (`mach_timebase_info`).

### Ending a process

macOS has no pidfd. It signals by audit token instead (`proc_signal_with_audittoken`; macOS 27.2,
xnu-13432, Apple silicon, 2026-12-07, and xnu-12377's published source). The token holds the PID
and a PID version, a 32-bit counter that each new process and each exec advances. The kernel
looks the process up by the PID, compares the version, and signals the process it found under the
reference it holds; any mismatch answers ESRCH and sends nothing. An unprivileged program without
entitlements gets the token of a process of the same user through `task_name_for_pid` and
`task_info(TASK_AUDIT_TOKEN)`, also for a hardened program that is not its child, and none for
another user's process. Observed with test processes only:

- After a real PID reuse (PIDs are given out in sequence and came round after 99,306 process
  starts, in 48 s of a tight loop), the earlier process's token did not reach the new holder.
- An exec advances the version and keeps the creation time, so a token read before it is refused.
- A kqueue `EVFILT_PROC` `NOTE_EXIT` watch reports the exit before the parent reaps the process, and
  cannot be registered on a zombie.
- The libproc wrapper answers the errno itself, not -1. Apple's header counts it as private, so
  TTAM looks it up when it first needs it.

The one difference from a pidfd: the token keeps the PID version the process was given at its
fork or its last exec, from a counter the whole system shares, which wraps after 2^32 steps. Most
of those steps can pass before TTAM reads the token, over the life of a long session. What must
then happen in the milliseconds between reading the token and the signal: the process exits and
is reaped, and a new process takes the same PID just as the counter gives out that same version
again. The kernel would take the new process for the old one.

## Git

Git 2.55.0 on Windows, 2026-12-23, in scratch repositories: `HEAD` holds `ref: refs/heads/<branch>`,
or a commit's hash on no branch, which is also so in the middle of a rebase. In a worktree and in a
submodule `.git` is a file, `gitdir: ` and the folder that has the `HEAD`: a full path for the
worktree, one relative to the file for the submodule and, with `worktree.useRelativePaths`, for the
worktree too. That folder of a worktree is `<main checkout>/.git/worktrees/<name>`; of a bare
repository's, `<repository>/worktrees/<name>`; of a submodule's,
`<main checkout>/.git/modules/<path>/worktrees/<name>`. A repository in the reftable format has
`ref: refs/heads/.invalid` in `HEAD` whatever branch it is on.

## Provider databases

`crates/ttam-core/src/providers/database.rs` opens every provider database, and clippy refuses any
other open (`clippy.toml`). What a user can rely on is in the [guide](guide.md#what-ttam-reads).

SQLite's own read-only open changes a database in WAL mode and makes its writer wait. Observed with
the bundled SQLite 3.54.1 on Windows 11 build 26300 (2026-11-23):

- With the writer open and idle, a read changed a read mark (one byte) in the `-shm`.
- After the writer closed, a read created a `-wal` and a `-shm` and left them.
- A read transaction made the writer's `wal_checkpoint(TRUNCATE)` wait out its whole one-second busy
  timeout.

So SQLite opens a provider database through a VFS of TTAM's own that opens the database and its
`-wal` read-only with full sharing, takes no lock, never opens the `-shm`, and refuses every create,
write, truncate and delete. Its connection runs in SQLite's exclusive locking mode, in which SQLite
keeps the WAL index in the connection's own memory.

| Provider | Databases in WAL mode | Evidence |
|---|---|---|
| agy 1.5.14 | its conversation databases and `conversation_summaries.db` | both had a `-wal` while loaded (Windows 11, 2026-11-22) |
| Codex | its state and history databases | a `-shm` beside them while Codex ran (2026-11-23, version not recorded), so WAL mode is inferred |
| Cursor CLI 2026.11.22 | each chat's `store.db` | bytes 18 and 19 of its header are 2 (Windows 11, 2026-11-23) |
| T3 Code 0.1.13 | `statev2.sqlite` | a `-wal` and a `-shm` beside it while T3 Code ran (Windows 11, 2026-11-28) |

### What the check proves

`crates/ttam-core/src/providers/database.rs` says what the check compares and why only WAL mode is
read.

- SQLite's recovery (`walIndexRecover`) reads a `-wal` only when it is longer than its 32-byte
  header, and then every whole frame up to the first one that is not valid. A commit writes its
  frame after the last frame in the log, never over an earlier one (`walFrames`), or starts the log
  again (`walRestartHdr`) with a new salt (read in the source of SQLite 3.54.1).
- A valid commit frame is not proof that the provider's COMMIT returned: with the bundled SQLite
  3.54.1 (2026-11-23), a writer with `synchronous=FULL` paused at its flush of the `-wal` had TTAM
  return the new value while an ordinary SQLite reader returned the old one.
- A `-wal` that is missing, empty or no longer than its header gives nothing that counts commits.
  Only the stamps tell. On Windows 11 build 26300 (NTFS) and on Ubuntu 24.04.5 (kernel 7.0, ext4),
  2026-11-23, both times of the file written moved at each of 20 commits and at each of 20
  checkpoints in each of the modes PASSIVE, FULL, RESTART and TRUNCATE.
- So a provider that, during one read, changes the database and changes it back to the same bytes is
  not seen when its last write falls in the same step of the file clock as its last write before the
  read began. TTAM takes no lock that would rule that out; the next pass reads again.

### What a read does to the provider's writer

- On Windows an open of a `-wal` was refused with access denied for a moment while the writer closed
  and reopened without pause, as for a deleted file that another handle still holds. The status
  behind the code, `STATUS_DELETE_PENDING` (`RtlGetLastNtStatus`), tells that from a file whose
  access list refuses the open.
- When SQLite's Windows VFS cannot open a file for a reason that may pass, access denied among them,
  it tries again after 25 ms, then 50, 75 and so on up to 250 ms, 11 tries over 1,375 ms, and then
  fails the open (`winRetryIoerr` in SQLite 3.54.1; a provider's own build can set other values).
- A read that nothing holds up lets go of the files by its pass's deadline, well within those
  tries. The deadline releases no handle, though: a file call of TTAM's that stalls can hold the old
  `-wal` past the 1,375 ms, and the provider's open then fails.
- On Windows a rename over the database file (`MoveFileEx` with `MOVEFILE_REPLACE_EXISTING`) fails
  with access denied while a read holds the file; a delete does not. Neither SQLite, Codex nor agy
  is known to replace its database that way (observed 2026-11-23).
- A read costs about 0.9 ms for each MiB of valid frames in the `-wal`, every time, since the index
  is built anew (release build, Windows 11, 2026-11-23). So a Codex pass reads the history once, for
  all the threads whose context it shows.

## Configuration

- The settings page edits the file through `toml_edit`, which stores everything since the previous
  item as a key's prefix. So a comment written after a list element belongs to the next element, and
  a reordered list keeps its comments by position.

## Ending a session

What it refuses is in the [guide](guide.md#what-it-refuses); the reasons the code cannot show
follow.

- A number is only ever a PID, because all-digit strings are also valid session prefixes and could
  name another process.
- A Codex or agy process whose whole argument list is not known is refused: Windows gives an empty
  list for a process whose command line it cannot read. A process can also rewrite its command line
  while it runs, so kill reads it again right before it acts.
- Only no subcommand, `exec`, `e`, `resume` or `fork` counts as the Codex CLI. An argument that
  reads as no subcommand word does not end the search for one, because it may be the value of an
  option TTAM does not know: codex-cli 0.171.0 takes `codex --enable shell_snapshot app-server` for
  its app server (its help text, Windows, 2026-11-23). In the
  [shared options](https://github.com/openai/codex/blob/rust-v0.171.0/codex-rs/utils/cli/src/shared_options.rs)
  and [interactive options](https://github.com/openai/codex/blob/rust-v0.171.0/codex-rs/tui/src/cli.rs)
  of that version (read 2026-12-22), `--yolo` is a flag but `--image` takes one or more paths.
  In `--image one.png exec --yolo app-server`, `exec` can be the second path. An unfamiliar
  option can also take several values, unless it carries its value as `--option=value`.
- Windows reports a parent PID even after the parent exited, so a stale entry can widen the refusal
  of TTAM's ancestors but never narrow it.
- **Windows.** An open handle keeps the process object and its PID, so PID reuse cannot redirect a
  `TerminateProcess` on the handle whose `GetProcessTimes` matched.
- **Linux.** The pidfd names the process that held the PID when it was opened. If the start ticks
  still match afterwards, that process has held the PID all along, so the signal cannot reach
  another one. `/proc/self` must name this process's own PID, else `/proc` belongs to another PID
  namespace. Without pidfd a check followed by `kill(2)` would leave a window in which a reused PID
  receives the signal, so nothing is sent.

## The machine interface

Measured on Windows 11 build 26300 (release build, 2026-11-22):

- Asking the kernel which processes hold one Codex writer lock cannot be interrupted. Over 300
  questions with about 710 processes at full load: median 193 ms, 99th percentile 2.07 s, longest
  2.24 s. So the end does not wait for the pass: the process exits a quarter of a second after it,
  as the [reference](json-schema.md#rules-of-the-conversation) says.
- With output that is not read, the exit came 251 to 270 ms after the end. The exit overshoots the
  quarter second by the system's timer tick, which ends the last timed wait, and on a loaded machine
  by the scheduler.

## The web view

`ttam web` makes a token and a mark for the run, each of 32 random bytes. Its link's fragment holds
the token and the fingerprint of the mark: the SHA-256 of its 64 hex digits. What a user can rely
on is in the [guide](guide.md#the-browser-view).

- **The token** keeps out every program that lacks it, web pages in the same browser included: no
  answer grants CORS, so another page can neither send the `Authorization` header nor read an
  answer.
- **The owner check** keeps out other users, who can read the token from the browser's command line
  in `/proc` on Linux, or on Windows from a log an administrator turned on, such as event 4688 with
  command-line auditing. On macOS 27.2.1 another user's command line cannot be read (all 229 such
  processes refused `KERN_PROCARGS2`, 2026-12-07); the check keeps out a link that leaked another
  way.
- **Ending a session** takes only a `Content-Type` of exactly `application/json`, which a cross-site
  form or simple request cannot send without a preflight that no answer grants. A confirm needs a
  ticket from an earlier answer, since the owner check proves who receives an answer, not who sent
  bytes queued on a connection.

### The run's mark

The run's mark keeps a page opened from the link from taking another program's answers for the
run's. The run sends the mark, in the `Ttam-Run` header, only with answers to requests that passed
the token check, and the fingerprint gives no way back to the mark. So a link seen only after its
run ended does not let a program that takes the port pass as the run. What it does not give: whoever
holds the link while the run lives and can connect to it as the same user can ask for the mark, and
later pass as the run once it has ended.

### The owner check on Linux

The client socket's owner is asked of the kernel's socket diagnostics (`NETLINK_SOCK_DIAG`, as `ss`
does) by the socket's four addresses. Reading it from `/proc/net/tcp` instead walks the kernel's
whole connection hash for each connection: on a WSL 2 kernel 6.18 with 131,072 hash entries
(2026-11-23), each lookup took 4.4 ms. A client whose socket is bound to a device
(`SO_BINDTODEVICE`) is refused, because the lookup names no interface.

### The owner check on Windows

- The client's row is taken from the IPv4 owner-module connection table (`GetExtendedTcpTable` with
  `TCP_TABLE_OWNER_MODULE_CONNECTIONS`). It names the process that bound the socket and when the
  endpoint was created
  ([MIB_TCPROW_OWNER_MODULE](https://learn.microsoft.com/en-us/windows/win32/api/tcpmib/ns-tcpmib-mib_tcprow_owner_module)).
- That process's creation time must be no later than the endpoint's, so a PID that went to another
  process is refused, and its token's user must be this process's. This proves the user and nothing
  finer.
- No documented call names the process or user behind a TCP peer from the socket alone, and no call
  looks up one row, so a lookup copies the whole IPv4 table, at 0.6 to 0.9 µs a row.
- Headless Edge 158 connects from its network service process and Firefox 160 from its main process,
  both as the user (Windows 11 build 26300, 2026-11-23).

### The owner check on macOS

Observed on macOS 27.2.1 (Apple silicon), 2026-12-07:

- No public call names the owner of another process's socket. The TCP table by `sysctl`
  (`net.inet.tcp.pcblist64`, `pcblist_n`) counts every connection in its header but lists only the
  asking process's own sockets; `netstat` sees all of them through the private entitlement
  `com.apple.private.network.statistics`. `LOCAL_PEERPID` works on Unix domain sockets only.
- `TCP_PEER_PID` (`0x204`, private `<netinet/tcp_private.h>`) on the server's end of a loopback
  connection names the process that last used the client's socket: the one that made, connected,
  sent or read on it last. xnu has it since at least xnu-2050 and in xnu-11215 (macOS 15). A PID
  alone proves nothing, so libproc then reads that process's descriptors
  (`PROC_PIDFDSOCKETINFO`, which refuses another user's process) for the client end of this exact
  connection, established, and the process's effective user (`PROC_PIDTBSDINFO`).
- Each client tried passed, the socket held by the process the kernel named: headless Chrome 158
  (its network service, "Google Chrome Helper"), headless Firefox (its main process), curl,
  Python and a Swift program on `URLSession`. The question took 0.6 µs and the proof 6 to 24 µs;
  another user's connection ends at one refused read.
- `struct tcp_connection_info` (`TCP_CONNECTION_INFO`) is 112 bytes here and 176 in `libc` 0.2.191;
  only its first byte, the state, is read.

Elsewhere `ttam web` does not start: no owner check runs there, and on other Unix systems `ps` shows
every user's command lines.

### Connections

On Windows each connection that `ttam web` closes leaves a TIME_WAIT entry behind, and
Chromium connects from a random local port, so a server that closes every connection after one
answer makes some of the page's connects fail (Windows 11 build 26300, 2026-11-28):

- Headless Edge 158 took its 296 local ports of one browser check from all over 49252 to 65534,
  with no order.
- A socket that asks Windows for a random port (`SO_RANDOMIZE_PORT`) failed to connect with
  WSAENOBUFS 4 times in 26,000 connections to a server that closed each one after its answer, and
  never in 20,000 that each ended in a reset, which leaves no TIME_WAIT. Without the option none
  failed in 20,000.
- Edge shows that failure as `net::ERR_NO_BUFFER_SPACE`, as on GitHub's `windows-2025` runners.

So a connection stays open after an answer that passed, and a page that polls keeps one.

### The page

- The confirm dwell lives in the page only: a server clock cannot know when the dialog appeared.
- In headless Edge 158 on Windows (2026-11-23) a pointer pressed on the stand-in and let go on the
  button gave no click at all, while a touch begun on the stand-in and lifted after the swap gave
  the new button a click. So the button takes a pointer's click only when that pointer went down on
  it.
- Text that agents and repositories write reaches the page on every pass: the content security
  policy with Trusted Types `'none'` and the page's lint against HTML strings are what keep it text.

## Terminal UI

The golden frames in `crates/ttam/tests/fixtures/frames/` are the visual reference. The session
table outranks every card, and cards never take a fixed share of the screen. Narrow and short
layouts drop whole columns, cards and summary items in a defined order, never by accident. Unknown
looks unknown: `—` or `?` in the same slot, never a guessed number. Greys dominate; colour marks
values (`crates/ttam/src/ui/theme.rs`).
