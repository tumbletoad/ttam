# Roadmap

TTAM is one app with one Rust backend and several entry points. Detection comes before new
surfaces, and the wire contract is stable before others build on it. A provider is added only as
far as its sessions and limits can be observed truthfully. What TTAM does today is in the
[README](../../README.md) and the [guide](../guide.md); how it is released is in
[Release](release.md).

## Next

These wait for nothing.

### Live usage that costs less

Every home but a Claude home is asked every minute, and a Codex query starts `codex app-server`
(about 1.3 s, 0.3 s of CPU and 90 MB on Windows). Most answers repeat the last one.

- **Ask by activity.** A home with a working session, now or in the last two minutes, is asked
  every 60 s; any other home every 300 s. A home that turns working is due at once once its last
  query is a minute old. An idle account's figures change only when a window resets.
- **No queries while no usage is on screen.** In the live view, a pass starts no query while
  neither PLAN, a group line with usage nor `U` is drawn: the settings page, help over the view,
  a terminal below the minimum size. A query already running still delivers, and `u` still asks.
  Nobody can see the answer.
- **Codex: no app-server while its rollouts already say it.** When the last query succeeded and a
  rollout of the same sign-in has a newer reading of every bucket that query listed, the next
  query counts from the oldest of those readings. What is shown does not change. A working Codex
  session writes its limits to its rollout anyway.

### Known defects

- **Ending a process whose ownership scan was incomplete.** Two passes that both miss a second
  thread's lock still let a process be ended that hosts another thread. An incomplete scan of the
  selected process should refuse.
- **A Codex server read as the CLI.** An unknown option whose value is exactly `exec`, `e`,
  `resume` or `fork`, before a server subcommand, reads as the CLI. This matters for which rows
  may be ended.
- **Events from a row that was unreadable for one pass.** A registration that cannot be read for
  one pass gives `ended` and then a second `started`. A row whose evidence is missing should be
  held, not ended.
- **Saving a setting freezes input while the save hangs.** Saving from the live view runs on the
  input thread, so a save to a folder that hangs freezes input until it returns. The save moves to
  a thread with a "saving" state.

### The browser view

The page shows what the terminal shows, apart from what stays in the terminal: the settings
editor, themes, view modes and pane hiding. Still missing from the page:

- the `E` panel with all events;
- the help's legend of states and terms;
- the line PLAN shows when no account has a reading;
- the `U` panel's line that says whether live usage is on or off.

### Actions on rows

Rows will list the actions they allow in an additive `actions` field. Actions stay separate
commands, never part of `query` or `stream`.

## Before the public 0.1.0

- A longer live run with several simultaneous Claude and Codex sessions, resumes, workflows and
  account homes, on Windows and Linux.
- The help text for "working" says the agent is generating or running a tool; match it to what
  the state proves (see the [guide](../guide.md#states)).
- The browser view in Firefox, Safari, on a touch screen and with a screen reader, and a real
  session ended from the page. It was checked only in headless Edge, and only the demo ended a
  session through the page.
- Claude usage by web request with a real rejected token, an account switch and an expired token;
  it was seen working on real accounts. A long watch of the usage resets.
- The memory peak and the CPU of a live view with real homes, measured with the current usage
  code.
- Name and trademark screening, and the release metadata for the registries.

### Not observed yet

What is qualified, and what is not, per provider. Each gap needs observing against the real
program before it is claimed.

| Area | Observed | Not observed |
|---|---|---|
| Codex context | Windows, paginated 0.150 to 0.167.2 rollouts of hosted and `exec` sessions | child threads (synthetic fixtures only), Linux |
| Codex account queries | Windows | configured app-scoped MCP servers |
| Claude plan usage | Windows: the usage service with Claude Code 2.1.330, the `get_usage` control request with 2.1.325; the service's `spend` and `seven_day_breakdown` blocks are seen and not used | what the `promo_credits` block holds, which is not read |
| Antigravity plan usage | Windows, agy 1.5.14, a personal sign-in | a business sign-in, a token file on Linux |
| Antigravity sessions | Windows, agy 1.5.14, the CLI in print mode and `agy acp` driven by a script; macOS, agy 1.5.25, the CLI in print mode with a shell tool call | the interactive CLI, a T3 Code session, a subagent, the approval wait, `agy acp` on macOS, Linux |
| Cursor plan usage | Windows, CLI 2026.11.22, a free account | its sign-in on Linux (read in the CLI's bundle only) |
| Cursor sessions | Windows, CLI 2026.11.22, interactive, two prompts without tools on Auto; macOS, CLI 2026.12.04, print mode with a shell tool call | the approval wait, a subagent, the ACP mode, a chat resumed after a forced stop, the interactive CLI on macOS, Linux |
| Grok plan usage | Windows, Grok CLI 1.0.92, a free account with one weekly period | a paid plan, a monthly or other period, several products, a reached limit, Linux |
| Grok sessions | Windows, Grok CLI 1.0.92: the TUI and `agent stdio` by hand, with a tool call and an approval wait; the folders of single-turn ACP sessions T3 Code started; a live T3 Code session with auto-approved tool calls; macOS, Grok CLI 1.0.104, headless `grok -p` with a shell tool call | an approval in a T3 Code session, subagents (documented as `<id>/subagents/`), compaction, a larger window chosen with `/context`, a resumed session, leader mode, the long-name `.cwd` folder, the TUI and `agent stdio` on macOS, Linux |

### Known collection gaps

- A cold one-shot can spend the shared 100 ms identity-probe budget on root bootstrap searches and
  omit workflow members, with diagnostics. A separate budget for bootstrap searches would fix it.
- In a session with hundreds of child files not read yet, a cold one-shot can omit a child that
  the live view shows some cycles later.
- After a compaction, a cold start whose re-appended history fills the 48 KiB recent sample can
  show the pre-compaction context until the next call.
- Registrations beyond the 512-entry sessions listing are never visited, and a malformed
  registration, or one rewritten every cycle, is read again each cycle. Each leaves the home's
  registration pass incomplete, with a diagnostic, so a Claude CLI whose environment does not say
  its home, or that has no registration read, stays unknown there.

## Waiting for something

- **Cursor working and idle state.** Rows stay without a state, because the CLI leaves nothing
  that proves one. This waits for a Cursor CLI that writes its turn record (`last_run`,
  `turn_timings`).
- **Sign-ins in a Linux keyring.** Antigravity's default home and the Cursor CLI on Linux keep
  their sign-in in the Secret Service, which TTAM does not read, so their usage is unavailable
  there. This waits for a Linux machine with these installs to qualify on.
- **Codex usage by web request** waits until the app-server's cost still matters after
  [Live usage that costs less](#live-usage-that-costs-less). Codex's own route,
  `GET https://chatgpt.com/backend-api/wham/usage` with the home's token and `ChatGPT-Account-Id`,
  answers with every window (codex-cli 0.171.0, Windows, 2026-11). TTAM keeps the app-server: the
  answer also carries the account's email and user ID, the scoped buckets' shape was not observed,
  and TTAM does not read Codex's token.
- **Query request IDs as plain integers** wait for the next change that raises `query_version`.
  `ttam query` accepts IDs such as `10e-1` and works out whether they are integers; it should
  accept only signed decimal integers in the safe range, which narrows the input syntax.
- **A standard schema validator in the tests** waits until the schemas need a keyword that the
  tests' own JSON Schema checker (`crates/ttam-core/src/wire/schema_check.rs`) lacks, when a Draft
  2020-12 validator crate's build cost pays off.

### A home that does not answer

A pass that waits on a read says what it waits for, and a one-shot mode gives up after 30
seconds, but no home updates while one hangs. Automatic recovery, where the other homes go on
updating, waits until a hung home is actually observed. The design constraints already known:

- The unit of recovery is one home's observation, accepted or dropped whole. Restarting all of
  collection loses the sign-in generations and time bounds that keep an old account's figures off
  a new one, and can repeat usage requests, renewals and refused requests.
- Usage admission, refusal waits and renewal limits belong to one owner for the whole run, and a
  start is reserved before it is dispatched.
- One time budget covers a whole request or pass, across retries.
- A row left out because its home did not answer makes ending any process of that home refuse,
  since the sessions it shares a process with are not known.

## Later, separate decisions

- Further providers. Candidates: OpenCode, the Antigravity IDE, and usage hubs that proxy several
  accounts. None was installed where TTAM is qualified.
- Notifications, remote aggregation, further management actions, further architectures and
  package-manager channels.
- No daemon, cloud account or orchestration.
- The rest of macOS support: signing (see [Release](release.md#platforms)), after which the sign-ins
  in the keychain are read by default.
