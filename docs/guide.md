# TTAM guide

What TTAM shows and why, what it reads, how to configure it and how it ends a session. The
[README](../README.md) is the short version, [account usage](account-usage.md) has a page of its
own, and how each provider behaves, as observed, is in the [design notes](design.md).

- [The live view](#the-live-view)
- [Sessions](#sessions)
- [What TTAM reads](#what-ttam-reads)
- [Provider homes](#provider-homes)
- [A home that does not answer](#a-home-that-does-not-answer)
- [Configuration](#configuration)
- [Ending a session](#ending-a-session)
- [The browser view](#the-browser-view)
- [Account usage](#account-usage)

## The live view

### Panes

From top to bottom: PLAN (account usage), AGENTS (the session table), DETAILS, EVENTS, HELPERS and
COVERAGE. PLAN, AGENTS and EVENTS show at start. DETAILS shows the selected session and is there
exactly while one is selected; nothing is selected at start. HELPERS lists processes that are not
sessions, such as servers, TTAM's own usage queries and the [T3 Code threads](#t3-code-threads)
that wait for their delegates. COVERAGE lists what TTAM could not read or check. The footer marks
gaps even when the pane is hidden. Press `C` to read every note in full, with gaps first. The list
updates with each collection. Use the arrow keys to scroll and `C` or Esc to return.

The top bar marks old counts with `stale` once the last scan is more than three collection
intervals and more than three seconds old. In very little space it can use `!` instead.
If a [read stalls](#a-home-that-does-not-answer), `◌` and the wait replace the clock or `stale`.

On Windows the terminal's title counts who waits for you, who failed and who works, as the top bar
does, so a tab or the task bar says it too: `2 waiting · 1 failed · 7 working · TTAM`. While a
collection is late the title begins with `stale` and counts from the latest snapshot. The title from
before comes back when TTAM ends. After a forced kill, or in a tab whose SSH connection to a Windows
machine was lost, the last count stays until the shell or you set another title. On Linux and macOS
TTAM leaves the title alone, because not every terminal there can bring back the one from before.

### States

| Mark | State | Meaning |
|---|---|---|
| `⠦` | working | the provider's latest persisted activity says a turn is in progress |
| `◆` | waiting | waiting for you: STATE says `approve`, `answer` or `dialog` where the app records which |
| `❯` | shell | running a shell command you started |
| `✗` | failed | an error or a usage limit ended the last turn |
| `○` | idle | loaded and idle |
| `‖` | suspended | the process is stopped |
| `…` | quiet | a reported subagent silent for 15 minutes; display only |
| `?` | unknown | no trustworthy activity signal |

- **Verified** means an exact live process (PID and creation time) owns the session. A retained,
  completed Codex thread can be loaded and idle.
- **Working** does not prove that tokens are being generated, nor rule out a hung tool.
- **Failed** sessions are still open. LAST ACTIVITY and DETAILS name the error: a usage limit, a
  rate limit, a server error, a refused sign-in or another `error`. The state lasts until the
  session's next message. Only Claude Code and Codex sessions show it: another can be `idle` after
  an error.
- **Reported** children are in-process subagents that Claude's lifecycle files report under a
  verified parent. They stay visible, in a softer style, but do not count as verified, since
  their own liveness cannot be proven. When the first scan lists more child records than
  the file limit allows it to read, TTAM tries recent ones from that list first. A file's
  age alone never puts a child in AGENTS.
  If a scan runs out of time while reading long transcripts, a child's latest tool can still
  be missing. Check COVERAGE. The live view can catch up and find more children on later scans.
  A subagent that was killed at work can show again, at first as `working`, if you open its
  session with `/resume` in a Claude Code that already ran then.
- **Unknown** means the source cannot safely establish the answer. COVERAGE and `ttam explain`
  say why: missing permissions, an unsupported format, a truncated read or another limit.

### Columns

AGENTS has, in this order: STATE, SURFACE, AGENT, PROJECT, MODEL, CONTEXT, LAST ACTIVITY, UP, CPU,
MEM and PID. Rows are grouped by provider and home; a group's heading line shows its account's
main limit, such as `week  36% 2d18h`, and the reading's state.

- **STATE** adds how long a session has been working, waiting for you or in a shell command, in the
  largest unit: `waiting 12m`. DETAILS and `--once` say it in full, and for `failed` and `idle` too;
  DETAILS also for `suspended`. For a session that waits for you it says what to do, where the app
  records it: `approve` a tool call or what it may reach, `answer` a question, or close a `dialog`,
  which can be one that you opened, such as `/cost`. `/waiting` finds all of them and `/approve`
  those. Claude and Grok record that they wait for you, so work that goes on after your answer
  counts from the answer. Codex and Antigravity do not: their turn counts from its start, and a long
  `working` can also be an approval you have not given. `failed` counts from the error. The time
  comes from the provider's record where there is one, else from the moment TTAM saw the state
  begin. In a session that was resumed it counts from its start here at the earliest. No record says
  when a process was stopped, nor since when Claude's subagents and Antigravity's sessions are in a
  state. So these show no time for a state that can have begun unseen, such as before TTAM opened,
  and never in `--once`.
- **LAST ACTIVITY** turns orange for a working session when the newest activity, model call and
  output recorded of it and of its current subagents are all 15 minutes old or older; so does `last`
  in DETAILS. The session may run a long command, hang, wait for an approval that its provider does
  not record, or keep no transcript for TTAM to read.
- **SURFACE** says where a session runs, such as `T3 Code`, `VS Code`, `SDK`, `exec`, `CLI` or
  `app-server`, or `—` while unknown (see [Surface](#surface)). A subagent shows one only when it
  differs from its parent's. The column is left out when no row has a surface.
- **PROJECT** is the folder the session runs in, and after it the Git branch that is checked out
  there: `~/Dev/api docs/openapi`. A worktree on a branch goes by the repository it is of, or by its
  own folder where that branch would read like another one of the repository. Where folder and
  branch do not both fit, the folder has its name alone, with the parents that tell it from another
  folder in the table: `api docs/openapi`. Then the branch is its last part, as in `api …/openapi`,
  or only `…` where the folder could not be told with it. DETAILS has all of them whole. A folder
  with nothing after it is on no branch, as in the middle of a rebase, or TTAM cannot tell.
- **CONTEXT** shows the latest model call's footprint alongside the output since TTAM opened,
  for example `59k 6% +3.4k`. With a measured footprint but no known window the share is `?`
  and the meter, if shown, is dashed. A new turn can show `— +725` while context is unknown.
  See [Context](#context).
- **CPU and MEM** count a shared process once. When several Codex sessions share one server, its
  CPU, memory and PID show on the group's heading line, labelled `host · 3 threads`, and the rows
  it hosts point to it with `↳ PID`. CPU is the average since the previous collection and shows
  `—` until a rate is known: at the first collection that sees a process, so in every one-shot
  run, and after a rest of more than a minute.
- When several processes have the same Claude conversation open, the likely writer carries its
  usage and children. The other rows show `↳ shared PID`, then `↳ PID` as CONTEXT narrows.
  If the whole PID won't fit, they show `↳ shared`.

On a narrow terminal columns go in this order: PID, UP, MEM, SURFACE, PROJECT, CPU and MODEL. Then
CONTEXT drops its extra space for output and then its meter, and LAST ACTIVITY its tool or error. An
output delta still fits beside `—`. AGENT narrows and finally CONTEXT, the state word with its time
and LAST ACTIVITY go. Without CPU, MEM and PID a shared server's `host 7700 · 3 threads` stands only
where the account's usage leaves room for it. What a column no longer shows stays in DETAILS. A long
project path is cut in its middle and keeps its ends, as in `~/Projects/…/docs/reference`.

### Context

The latest observed model call's input, cache and output tokens, with the observation's age in
DETAILS. A cumulative total is never shown as context.

With a known window, `0%` means zero tokens and `100%` means exactly the window size.
Near those points, `<1%` and `>99%` distinguish a partial window. Just over the window
the table shows `>1×` and full DETAILS shows `>100%`. When two different counts
would both read `200k`, full DETAILS and plain text give both counts in full.
The selected session’s pane can shorten `199,999 of 200,000` to `199,999/200,000`
or omit separators to keep the share beside it. Press Enter for the full reading.
The share compares the last observation to the window. It does not predict when
the provider will compact the conversation.

- **Claude Code.** After a compaction, Claude Code's own post-compaction count
  (`compactMetadata.postTokens`) is current until the next call. The window comes from the session's
  [status line export](account-usage.md#claude-codes-status-line-export), else from TTAM's table of
  documented models (`crates/ttam-core/src/claude_models.rs`, which knows the `[1m]` suffix). A
  model the table does not list leaves the window unknown. Claude Code can repeat old calls after
  compaction. When TTAM skips ahead in a long log it checks up to 4 MiB behind its sample for a
  newer compaction. These checks, the searches for missing readings and the reading of more than 64
  KiB that a session wrote since the scan before share 100 ms per home and scan. The last two also
  share 16 MiB. Child identity checks have their own allowance. While a check is pending, even a
  one-shot report leaves the context unknown. If a read fails, TTAM retries on later scans within
  the same limits, even if the file has not grown. An unreadable child and its descendants disappear
  from the list. While TTAM can still track those transcripts, a failed read alone records no end or
  restart.
- **Codex.** Context and window come from the rollout's newest token count measured at or after
  the latest turn start, so a new turn shows unknown context until its first model call ends.
- **Antigravity.** The newest model call's input and cache-read tokens. No source records a
  window, so the share is `?`.
- **Cursor CLI.** The context and window that the chat's store records for its newest turn.

The JSON field `usage.context_capacity_source` names where a window came from. Output since TTAM
opened counts positive output deltas after the first collection, deduplicated by message where the
provider allows. Output from before TTAM opened does not count. The table keeps the unit with
the count (`k` for thousands, `M` for millions).

### PLAN

PLAN has a block per account. Homes signed in to one account share a block, named by all of them
(`codex-work + codex-personal`). A block's head names the account and its plan, and at its right
edge the reading's state:

| Head | Meaning |
|---|---|
| `● 0m` | a live reading, its age in minutes |
| `○ cached 14m` | a cached reading and its age |
| `! failed · cached 9m` | the latest query failed; the figures are older |
| `! refused · cached 6m` | the service turned TTAM away, and TTAM waits before it asks again |
| `! unseen · cached 25m` | the home could not be looked at |
| `⊘ expired · cached 3h00` | the sign-in has expired |
| `⊘ sign-in not read` | the sign-in may be kept where TTAM does not read it, such as the macOS keychain; the note names the store when TTAM knows it |
| `⊘ account not shown` | the Claude home's own `settings.json` may have Claude Code sign in with something other than the saved account, such as a gateway's token; the reason names the setting |
| `⊘ no plan usage` | the account has no plan usage to read, such as an API key sign-in |
| `◌ asking` | the first query is running; `◌` before a state means a query runs |
| `— not read` | no reading and no query |

Under the head each limit has a line: label, meter, share used and time to its reset
(`week · Fable  ━━━━━━━━━━  58% 2d18h`). A Claude or Codex account always lists its five-hour and
weekly limits, a missing one as `—`. `– reset` marks a window that restarted after the reading,
`✗` a reached limit, and `○` a limit read five minutes or more before the rest of the account. A
limit on part of an account, such as one model family, always shows its scope.

Only exact readings show `0%` or `100%`. When rounding would hide a fraction, PLAN, the group
lines and `--once` show `<1%` or `>99%`. The detailed view (`U`) and `ttam usage` show `<0.1%` or
`>99.9%` at their finer precision. A provider can report a reached limit at any share.

`│` in a meter stands where the limit's time had come to when it was read: a meter filled beyond it
is used faster than the time passes. Where a limit would run out well before its reset at the rate
it is used, the time until then stands in yellow before the meter (`week  out in 1d4h`, or `~1d4h`
where there is less room). It shows once a tenth of the window has passed, and only for a limit that
would run out more than a tenth of the window before its reset, while no spent limit stops its use
until after that time. A limit whose length or reset the provider does not say has neither.

The rate is the average since the window began. For a window of hours, such as the five-hour one, it
is the rate of the last hour as soon as TTAM has readings 15 minutes apart, so the forecast follows
what you do now. With two points or less used between them it shows no forecast, as half of that can
be rounding. `U` says which of the two rates it is, and how much of a limit the last hour used
(`40.0% used, +26.0% in 54m`). A reset of the usage within a window makes the average too low.

The last line has a Claude account's usage resets (`resets 2 · 4d6h`), extra usage and credits. A
dim line says what the state leaves open. `U` lists every account, window, reset, read time and
source.

`U` also says who used the account in the last hour. `wrote  21k tokens in 1h · ttam-ui 78% · Lint
the workspace (ended) 11% · sdk-docs-6f 10%` names the sessions that wrote the most, each with its
subagents. What a Codex agent wrote that a Claude Code session started is on the Codex account, under
the name of that session. When TTAM finds a home signed in to another account, that account begins
at nothing. A limit counts more than what a model writes, so the shares point to who uses the plan
and are no parts of the limit.

When an older limit is also reached, PLAN shows `✗` and `U` gives both the reason and the reading's
age. A window past its reset loses its old share and any limit tied to it. A separate account
restriction stays, even when it uses the same words. Where usage fits on the group line,
`✗ account` takes priority after the main limit. In `✗ account +1`, one other limit or model
family has reached its cap. At narrow widths the same warnings read `✗acct` and `✗acct+1`.
The state can shrink to its mark. PLAN and `U` give the reason, and `U` keeps the reading time.
Without a reset time, TTAM knows the window is over once its full length has passed since the
reading. With neither a reset time nor a length, TTAM keeps the limit until the reading changes.

Missing data is unavailable, never zero.

### Timeline

`t` adds the last hour to the session table: for each row a strip of equal parts, each with the
state that took most of it, and beside it how long the row worked and how long it waited for you.
Codex and Antigravity record no wait, so theirs counts as work. The table leaves out columns to make
room, as in a narrower window, and a second `t` brings them back. The line above the table adds up
the sessions, without their subagents, and with a filter only those that match. In a window with
room for it a group's heading line adds up the sessions of its home the same way. Two homes of one
account have a line each. On the browser page `t` opens the same as a pane.

The WORKED and WAITED columns here and in [Projects](#projects) show seconds for times under
an hour, as in `5m01s` and `5m59s`. A heading can leave off the seconds to fit.

Two sessions working for the same half hour add up to an hour of work. To see the time on
the clock, look for the green bars when work overlaps. **1+ working** counts time with at
least one session working, **2+ at once** counts time with at least two, and **peak** is
the most working at once. The bars show the peak in each part of the hour, from left to
right. In the browser, point at a bar for that minute's peak. A narrow terminal shows
fewer totals and a small borderless table leaves out the bars.

In the terminal, select a session and press Enter, then End for **LAST HOUR**.
Use Left and Right to compare sessions. If the section is taller than the window,
scroll up to see the rest. On the browser page it is part of a chosen session's DETAILS.
It lists how long the session spent in each state it showed, including short waits that
do not fill a cell. For repeated waits, failed periods or stops it also shows the count, the
longest one and the length of any still open.
A wait seen again after a gap counts separately, as it does in `W`. A failed period is a time in
`failed`, not an error: a question, a stop or a gap divides one, and two errors in a row can be one
period or two. [EVENTS](#events) tells errors apart. **history** says how much of the hour the strip
covers when it starts late. That includes time marked **unknown**. **wrote** gives the output count
and its own time span, even in a narrow window.

WROTE, in a window with room for it, is the output tokens of that hour, by the times in the agent
apps' own records. A row's number includes its subagents, also those that have ended, so the line
above the table counts each token once. TTAM counts what a session writes after it first reads it.
`wrote 12k in 23m` says that it first read one of the sessions in the line 23 minutes ago and the
others later, however long TTAM runs. For Codex and Claude Code it can also say that a session wrote
more between two collections than TTAM reads back, until 23 minutes ago. A plan limit counts input
as well, so WROTE hints at which session uses a limit up and does not measure it. A dash is a row
whose output TTAM has not read, or only once, or not in the last hour.

A strip begins where TTAM first saw the row, or where the provider dates the state it then had, and
stays blank before that. TTAM keeps the timeline in memory, so it starts anew with TTAM, and a
session that ends takes its row along, until the same process opens it again. A state shorter than
the pace of the collections can be missed, and a row keeps its last 100 changes. `?` in the strip
counts as neither work nor waiting. It marks a state TTAM does not know, the time in which a T3 Code
thread that waits for its delegates has no process or a session was closed before its process opened
it again, or more than a minute in which TTAM could not read the row. With `--interval 60` that
includes a collection that takes longer than ten seconds.

Press `W` to see individual pauses in that hour, longest first. Two five-minute waits
have separate lines even if the agent has gone back to work. `◆` means waiting for you.
Where space allows, PAUSE says what the agent asked of you at the last scan of that wait.
AT SCAN gives the session's state at the latest scan. A session that needed approval then
may need an answer now. Both columns describe waits with the same words as STATE.
`waiting` alone means the reason was unknown.
`✗` means an error ended the turn and the session stood still. `‖` means the process
was suspended. The list includes subagents still in AGENTS and the
[ended sessions](#projects) that TTAM keeps for the hour. An ended session has `▼` before
its name and `ended` in AT SCAN.
The AGENTS filter searches each live session as it is now. For ended sessions it
searches the name, provider, folder, repository and the label `▼ ended`. The filter
searches parts of words, so `ended` also finds `suspended`. Use the `▼` mark to match
ended sessions. Parents shown only for context stay out.

Use ↑ and ↓ to pick a pause. For a live session, AGENTS highlights it when the table fits
above the list. Press Enter to select it, even if it has gone back to work. Esc keeps your
previous selection. The marker follows the pause as the list changes. It clears if the pause
leaves the list or its session ends or returns. Enter stays in PAUSES on an ended session
or without a pick.

When space permits, PAUSES shows how long any of those sessions waited for you, and how much of that
time had two or more waiting at once (`1+` and `2+` for short). If two sessions wait for ten minutes
each and overlap for four, that makes sixteen minutes with someone waiting, four with both. Only
recorded waits count. A failed session or a suspended process adds no time to either figure.

`peak` is the most sessions waiting at once. A question seen just once still counts
at that scan, even if its wait reads `0s`. Where there is room, the bars run
from an hour ago on the left to the last scan on the right. A bar covers one minute, or up
to five in a narrower terminal. It shows the most sessions waiting at once in that interval.
The baseline means no wait. A full bar reached the peak. Two waits in the same bar count
as two only if they overlap.
In the browser, open PAUSES and point to a bar to see that minute’s count.

TIME counts just the part in that hour. END says how long before the last scan the pause ended, or
`open` if it was still in progress. A time with `?` marks the start of a gap in coverage or the last
scan that saw an ended session still paused. TTAM stops counting there because it cannot tell when
that pause ended. A wait after a gap gets a separate line.

An agent can ask again before the next scan. If the provider dates both questions and
the second began after TTAM last saw the first, TTAM counts a new wait. Only the time
seen up to the last scan counts for the first wait. If it appeared at that very scan,
TTAM keeps the one millisecond it saw and shows `<1s`. Any time left until the next
question is unknown.

Tab switches between all events and pauses. Press `W` again to close pauses, or Esc to close either
view. On the browser page PAUSES says how long sessions waited, and `W` opens the list.

### Events

Press `E` for the latest 30 events, newest first. `▲` marks a start, `▼` an end, `◆` a wait for you,
`✗` a turn that failed and `‖` a suspension. A session that was open before TTAM has no line until
something changes. One that TTAM first sees later, and that already waits, failed or is suspended,
has at most its start. A narrow line can leave out the provider and, if space is tighter, show just
the mark and the session name. A short provider label stays when it helps tell similar names apart.
Models appear when every line fits with them at your chosen spacing.

`↑` `↓` picks an event, which stays picked while newer ones come in, until it leaves the list.
AGENTS highlights its session when the table fits above the list, and Enter selects it. An event
leads nowhere while AGENTS does not have the session, because it ended or the filter leaves it out.

### Resources

Press `R` to see the busiest hosts and helpers, even when AGENTS is filtered. A host is a
process running one or more agents. A shared server appears once with its thread count.
Tab switches between CPU and resident memory and keeps the same process picked. Home
takes you to the top of the list. Press `R` to return to the same selection in AGENTS.

Pick a host with ↑ or ↓ and press Enter to see each agent on it, including subagents that
run in the same process. The state shown for the host comes first. CPU and memory belong to
the whole process. Pick an agent and press Enter to select it in AGENTS. Names that do
not match your filter are dim and cannot be selected. Esc goes back to the processes,
then closes RESOURCES.

SHARE follows the column marked ↓. It shows how much each process contributes to that total,
including helpers. The dashboard summary counts hosts only. A dash in SHARE means the total
is zero or a rate is missing.
On narrow screens, `h` marks a helper.

AGENTS, in a window with room for it, is what the agents of a host do now: `waiting` where one of
them waits for you, else what the busiest does, so `idle` means that all of them are. Its time
counts from when the last of them went idle or started there, and is missing where TTAM does not know
that for each. An agent that the host no longer has does not count, so a server can have been at
work since. `agents idle over 1h: 3 hosts, 1.1G` in the heading adds up the memory of the hosts whose
agents have all been idle for an hour or more. A helper has no agents.

CPU is a percentage of one core and can exceed 100%. A small positive rate that would round to
zero reads `<0.1%`. RECENT CPU and PEAK CPU cover up to 12 known
readings since the last collection gap. The charts share a scale, newest reading on the right.
The history skips missing readings and is available for hosts only.

On the browser page RESOURCES says what the processes use together, and `R` opens the list. A click
on CPU or MEM in its first line sorts it. Click a host for its agents, then a matching agent
to see its details. You can also use ↑ and ↓ then Enter. Esc goes back.

### Projects

Press `P` to see which project the last hour went to, across agent apps and accounts, even when
AGENTS is filtered. Each line adds up the sessions of one folder: how long they worked and waited
for you, and the tokens they wrote. A folder in a worktree counts for the same folder of its
repository, and a folder below another one has its own line.

Projects start in order of time worked. Press Shift+Tab to see where sessions spent the most time
waiting for you, even if they have since resumed. Tab cycles through WORKED, WROTE and WAITED.
SHARE follows the column marked ↓. A project with 15 of the 30 minutes spent waiting has a 50%
wait share.

Pick a project with ↑ or ↓ and press Enter to see which sessions contributed. Each share is
now of that project's total. Tab and Shift+Tab sort either list and keep the pick. Pick a
session and press Enter to select it in AGENTS. This works only if the session is still
there and matches the filter. Esc goes back to the project list. Press `P` to close either list.

AGENTS says what the project's agents do now, as in [resources](#resources). The times and tokens
are those of the [timeline](#timeline), and here a session that ended in the hour still counts, up
to when TTAM last saw it. `2 +1` in SESSIONS is two sessions and one that ended. Where all have
ended, AGENTS says how long ago TTAM last saw one of them. TTAM keeps at most a hundred ended
sessions: past that it drops those it saw longest ago.

On the browser page, press `P` to open PROJECTS. Click a project or pick one with ↑ or ↓ and
press Enter. Do the same on a live session that matches the filter to go to its row. From
that row, `P` returns to the list. WORKED, WROTE and WAITED sort either list. Click
All projects or press Esc in the list to go back.

### Layout

The session table always shows. Up to 40 columns or 12 lines it fills the window without a
border. The other panes take room in the order of `layout.priority`: by default the table, PLAN,
EVENTS, DETAILS, HELPERS and COVERAGE. A pane that does not fit at its smallest is left out; the
table scrolls, EVENTS shows fewer events and DETAILS is clipped. EVENTS, HELPERS and COVERAGE
share rows of cards, two columns from 150 terminal columns and three from 240.

Below 20 columns or five lines, TTAM shows a summary. After a resize, wait for the controls
to reappear before typing. TTAM ignores edits read while the screen was being restored.
Esc still backs out. While typing a filter or path, `q` cannot quit. Ctrl-C still quits unless
an open confirmation takes the key.

### Keys

| Key | Action |
|---|---|
| `↑` `↓` `j` `k`, PgUp PgDn, Home End | select a session; DETAILS shows it |
| `w` | select the next session shown waiting, or failed where none waits |
| `W` | [waits, failed periods and stops](#timeline) in the last hour, including waits that overlap |
| `Enter` | full details of the selected session |
| `←` `→` | in full DETAILS, move to the previous or next matching session |
| `/` | filter sessions by one or more words |
| Esc | close an overlay or the settings page; on the dashboard clear the filter, then the selection |
| `p` `e` `h` `c` | show or hide PLAN, EVENTS, HELPERS, COVERAGE for this run |
| `E` | all events, newest first. ↑ or ↓ then Enter to select a session. Tab switches between events and pauses |
| `R` | processes by CPU or memory, Tab to switch. ↑ or ↓ then Enter for sessions on a host and again to select a match |
| `P` | [projects](#projects) in the last hour. Tab or Shift+Tab to sort, ↑ or ↓ then Enter for sessions and again to select a match |
| `C` | the current stalled read, if any, then all coverage notes, gaps first |
| `U` | usage details |
| `t` | show or hide the [timeline](#timeline): what each session did in the last hour |
| `u` | refresh live account usage now |
| `s` | the [settings page](#settings-page) |
| `x` / `X` | end the selected session's process / force it |
| `?` | help |
| `q`, Ctrl-C | quit |

Try `/codex working` or `/T3 Code edit`. Each word matches part of the same agent's name,
project, branch, model, effort, state, provider, profile, surface, tool, agent type, liveness
(reported or verified), session ID or PID, in any order and without regard to case. Enter keeps
the filter and Esc clears it. Parents that do not match stay visible with dim names. Selection
skips them and the count lists them separately when there is room.

To compare sessions, scroll a field such as **context** to the top of full DETAILS.
Use Left and Right to see that field in other sessions. On a shorter page it may
sit lower down. When the field is missing, TTAM shows its section. Press Home to
compare from the top. Press End or scroll to the bottom to keep the end of each
page in view until you scroll back up.
Esc returns to the table with the last session selected.

The live view also ends when its terminal closes, and on SIGTERM, SIGHUP or, on Windows, Ctrl+Break.

`NO_COLOR` turns colours off. `--plain` prints a plain stream in an interactive terminal, and
redirected output is one plain snapshot.

### Bell

With `bell = true`, in the file or on the [settings page](#settings-page), the live view rings the
terminal's bell when a session starts to wait for you or an error ends its turn: once for all in the
same collection, and also for a session that the filter hides. What you notice is the terminal's own
choice, such as a sound, a flash or a mark on its tab, and tmux can mark the window.

It rings for a session that TTAM sees start to wait or fail, for a new one that does so when TTAM
first sees it, and for a second question or error that the agent app dates later than the first. It
is silent for sessions that already waited or had failed when TTAM started, for the old error of a
session that you resume, for a subagent that failed, and in the demo. Claude Code sessions ring for
both, Grok sessions for a question and Codex sessions for an error. Antigravity and Cursor sessions
record neither.

## Sessions

### What counts as a session

Other programs start a provider's CLI only to ask it something, such as its usage limits, and the
provider registers that process as a session. So a session becomes a row only once TTAM has seen
evidence that it started a prompt. Until then it is in no row, count or event: its process is
listed under HELPERS as `no prompt seen`, and `ttam explain` says which sources showed none and
which could not be read. Once seen, a prompt stays seen while the session is observed. A session
whose every source cannot be read stays a helper until one can.

| Provider | Evidence of a prompt, any one enough |
|---|---|
| Claude Code | a child row, a registration that shows a turn, a model request, its reply or its error in a transcript |
| Codex | a thread row, a turn or a spawn edge, or a turn in its rollout |
| Antigravity | a step, a user input or model reply in its transcript, or a summary that names a parent |
| Cursor CLI | a chat shows only from its first prompt |
| Grok CLI | a turn in the session's events, or its signals of an ended turn |

A row of the same conversation that shows a prompt counts too. TTAM's own usage queries are marked
and are never sessions.

### Surface

- **Claude Code** names it in the session registration's `entrypoint`, such as `t3-code`.
- **Codex** records the client a thread was started under as its `originator`, such as `T3 Code`
  or `codex_exec`, else its `source`. The app server writes `vscode` there for every client, so
  that value shows as `app-server`.
- **Antigravity** records no client. An `agy` session without a subcommand is `cli`. A session of
  `agy acp` is named after the program that started that server, such as `t3-code` for
  `T3 Code (Beta).exe`, where Windows proves it did; otherwise, and always on Linux and macOS, it
  is `acp`.
  An `agy` process whose arguments could not be read has an unknown surface.
- **Cursor CLI** sessions are `cli`.
- **Grok CLI** records no client. A `grok` session without a subcommand, the TUI or `grok -p`, is
  `cli`. A session of `grok agent stdio` is named after the program that started it, as for
  Antigravity, else `acp`. A Grok process whose first word may be a subcommand or a prompt has an
  unknown surface.

DETAILS and `explain` say which evidence named the surface.

### T3 Code threads

T3 Code ends a thread's provider process two minutes after its turn ends, also while delegate
threads it started still run, and starts it again for the thread's next turn. Such a thread is not
an agent while it waits: HELPERS lists it on the T3 Code process, for example
`T3 Code thread · waiting for 2 delegates`, and it is in no count. Its row gives no `ended` event
then, and its next turn's row no `started` event. It waits while T3 Code's state says the thread
is open and a running delegate has a row on a verified T3 Code process. After its last delegate
it stays while its next turn is under way, and for up to 30 seconds between the two, as long as
one of the last hosts still runs. Archived and deleted threads cannot confirm a wait.
`explain` lists each waiting thread.

If a thread's delegates run on different T3 Code processes, TTAM verifies each separately.
HELPERS shows the thread once, on the host with the lowest PID among those delegates.
Its CPU and memory figures belong to that process alone.

T3 Code writes its state often, so a read can find it changing. Then the last answer stands for up
to 30 seconds while the same T3 Code process runs, with a coverage note. A delegate on a
replacement process counts again only after a fresh read, even if the old host still runs.

If TTAM cannot read or identify a row's home, that row counts neither as a waiting thread nor
as a running delegate. Other threads can still wait for their own verified delegates.

If a delegate goes missing this way and its host still runs, the 30 seconds count from the
last fresh read that confirmed the same running delegate, even if both homes were unreadable.
Seeing the wait for the first time from a cached answer does not restart the clock.
A broken link needs a visible delegate to establish another wait. If the waiting thread's
own home is unreadable, TTAM defers its end even if the host exits. The thread may already
have returned on another host.

Known limits:

- Only the state in `~/.t3/userdata` is read. Without it, TTAM cannot confirm a wait.
  A coverage note explains why.
- A delegate that itself waits for delegates has no row, so it does not count.
- A turn that T3 Code never finishes keeps a waiting thread from ending until it does or T3 Code
  exits.
- A thread that was waiting when TTAM started has a `started` event at its next turn.
- When a thread's process ends and no pass sees it wait, its row ends and its next turn's row
  starts. The last delegate might finish between passes or its home might be unreadable then.
  At a long interval this is more likely.
- T3 Code's process is observed on Windows and macOS; on Linux its name may not be recognised, and
  the row then ends, with a coverage note.

### Codex

A thread's state, last activity and parent come from the indexed state and turn-history databases
in its home (`state_*.sqlite`, `thread_history_*.sqlite`). In a home without them, as an older
Codex leaves it, an owned thread still shows with its state and context unknown; without the state
database its parent is unknown too, and it cannot be ended from TTAM.

### Antigravity

An `agy` conversation shows while a process holds its database open: while the conversation is
active and for about 30 seconds after, and for the CLI also while it holds the conversation's
presence lock, which it does until it exits. An idle session of `agy acp` holds neither, so it is
not shown until it is active again, and a coverage note says so. Its state comes from the
conversation's newest step and summary, its model and context from its transcript.

### Cursor CLI

A chat of the Cursor CLI (`agent`, `cursor-agent`) shows while the CLI's process holds the chat's
store open: from a new chat's first prompt, or about two seconds after it resumed a chat, until
the CLI exits, also while idle. Its model is the one the newest answer names. Its folder and title
come from the chat's `meta.json`; without a folder the project is unknown, since one CLI can hold
chats of several folders.

Known limits:

- A chat is idle once its store records the end of its newest turn, and unknown otherwise, never
  working: one that works, waits for your approval or was stopped with Ctrl+C looks the same there.
  The Cursor CLI 2026.11.22 records no end, so its chats stay unknown.
- Last activity is known only of an idle chat. Output since start and effort are unknown.
- TTAM does not end a Cursor chat; exit it in the CLI, such as with `/quit`.
- A CLI that shows no chat is listed under HELPERS, and `explain` says no chat store of it was
  found. A chat resumed after a forced stop is looked for among older stores, in turn.
- While every CLI shows a chat, TTAM stops looking for further chats, so one that a process
  resumed in place may be missing; `explain` says so on each chat. TTAM never claims it found
  every chat.
- Composers of the Cursor IDE and sessions of the CLI's ACP mode are not shown.
- A chat that Cursor marks as a subagent's shows as a root, since its parent is not read.
- Cursor sessions are observed on Windows and macOS; the Linux path follows the CLI's code and is
  not qualified.

### Grok CLI

A session of the Grok CLI shows while a Grok process (`grok`, or the `agent` in `~/.grok/bin`)
holds the session's `events.jsonl` open, which it does from the session's start until it exits,
also while idle. Its state is the newest turn's in that file: working, a tool running, waiting for
approval, or idle once the turn ended. A session that a new process resumed is idle until that
process starts a turn. Its folder, title, model and effort come from its
`summary.json`, its context and window from the `signals.json` Grok writes at the end of each turn.

A subagent shows below its session until it ends, by its type and the task it was started for. One
that another subagent started is below the same session, where Grok records it. TTAM takes this from
the record that Grok keeps of the subagent in the session's folder. Without one record that names
both, the subagent shows as a root. Where Grok marks the session as a subagent's, DETAILS says why.

Known limits:

- Before the first turn ends the context and its window are unknown, and during a turn they are
  those at the end of the turn before.
- Output since start is not read. A long answer can push the last tool out of the part of the
  session's events that TTAM reads.
- One Grok process can hold several sessions, such as after `/new`; each is a row, and the
  process's CPU and memory count once. TTAM does not end a Grok session; quit it in Grok, such as
  with `/quit`.
- A Grok process that holds no session is listed under HELPERS: a short command, a TUI at its trust
  prompt, or one whose resumed session is looked for among the older sessions, in turn. The older
  sessions are looked at when a Grok process starts or stops showing a session, and again after
  ten passes with nothing left to ask about. While every Grok process shows a session, TTAM looks
  only at sessions changed since the earliest of them started, so one that a process resumed may
  be missing.
- A record of a subagent over 64 KiB is not read, and the subagent shows as a root. The record holds
  the subagent's whole prompt.
- Compaction was not observed.
- Grok sessions are observed on Windows and macOS, subagents on Windows alone; the Linux path is not
  qualified.

### macOS

On macOS (Apple silicon) TTAM shows Claude Code, Codex, Antigravity, Cursor CLI and Grok CLI
sessions, those T3 Code hosts among them; a Claude Code session that T3 Code hosts is named after
its thread. Known limits:

- `ttam web` was tried with headless Chrome and Firefox, curl, Python and a program on Apple's
  URLSession, and not with Safari ([who can connect](#who-can-connect)).
- On Linux, Codex asks for SIGTERM to be sent to a tool command it started when Codex itself ends,
  which the command can ignore. macOS has no such request, so a tool command a Codex session was
  running may go on after the session is ended.
- Antigravity, Cursor CLI and Grok CLI sessions were checked with one session of each app's
  print mode. Their interactive CLIs, `agy acp`, `grok agent stdio`, a session T3 Code hosts, a
  resumed session and subagents were not.
- A Claude Code registration names its process's start to the second, so a Claude Code process
  that takes over an ended session's PID within the same second would be taken for it.
- Another user's processes on the same Mac are not read, so their sessions are not seen.
- A T3 Code thread renamed after its session started may keep its earlier name in the row.
- Sign-ins kept in the keychain are read by default, through Apple's own tool as the apps read
  them, so normally nothing shows. At the Mac's screen, a locked keychain or an item that wants
  confirmation can still bring a dialog ([account usage](account-usage.md#the-macos-keychain)).
  In an SSH session without access to the screen, a locked keychain cannot ask, so nothing
  appears and Claude, Antigravity and Cursor accounts show `⊘ sign-in not read`; an unlocked one
  answers there too, for an item that lets the tool read it without confirmation. An item whose read was refused, ran out of time or gave an unclear answer is
  not read again until TTAM starts again. For Claude, TTAM then keeps the cached reading and
  starts no Claude Code for that home, as when the home has no login keychain; an item the tool
  does not find is looked for again, and TTAM still asks Claude Code. `--no-keychain` or
  `[usage] keychain = false` turns the read off, and TTAM can then ask Claude Code for that home
  again. A Claude home is found under the path TTAM knows it by:
  one that Claude Code was given under another spelling, or one whose path is not ASCII, is not
  read. A Claude sign-in large enough for Claude Code to split it over more items is not read, and
  Claude Code answers for it. A Cursor CLI signed in with an API key shows that no sign-in was found.
- Intel Macs are not checked.

## What TTAM reads

Collection is passive. TTAM installs no hooks, edits no agent configuration, makes no model calls
and writes nothing to an agent's files. It reads no credential except the saved sign-ins that
[account usage](#account-usage) needs.

**Process environments.** To learn which home a running agent uses, TTAM reads from its environment
`CLAUDE_CONFIG_DIR`, `CODEX_HOME` or `GROK_HOME`, and `HOME` (`USERPROFILE` on Windows), which holds
the default home; of a Cursor CLI process `CURSOR_CONFIG_DIR` and `XDG_CONFIG_HOME`. On Windows it
also asks for the profile folder of the user a process runs as, which Codex uses for its default
home. An Antigravity process names its home in its arguments instead. An environment can hold
secrets: nothing else from it is kept, shown, logged or written out.

**The Git branch.** In each session's project folder and the folders above it TTAM looks for `.git`,
as Git does, and reads the branch from its `HEAD`, at most every ten seconds unless a session with
another folder appears. A worktree's `.git` also names the repository it is of; the worktree of a
submodule, or of a repository that is not in a `.git` folder, goes by its own folder. TTAM runs no
`git` and reads nothing else of a repository. While one of the folders is on a drive that does not
answer, every session keeps the branch read before for up to half a minute and then shows none; one
pass waits for it, 0.2 seconds, and no other. macOS can ask whether your terminal may read a project
in Desktop, Documents or Downloads; without that the session shows no branch.

**Claude Code's settings.** Of a Claude home's `settings.json` TTAM learns only whether it hands
Claude Code [another sign-in](account-usage.md#claude), by the names of the variables in `env` and
`apiKeyHelper`. The file can hold secrets: no value from it is kept, shown, logged or written out.

**T3 Code's state.** While a session that T3 Code hosts runs, TTAM reads which threads are open
and which of their delegates run from T3 Code's `statev2.sqlite`, with one small indexed query per
pass, the same way as a provider database. It reads nothing of T3 Code's messages, sign-ins or
settings.

**Provider databases.** A provider's SQLite database is read with short, bounded queries through a
file layer of TTAM's own that only reads. It creates, writes and deletes nothing, takes no lock and
leaves every file open to the provider's writes and deletes, so a read changes no byte in the
provider's folder. After a read TTAM checks that the files did not change; a read during which the
provider wrote is tried once more, and after a second change the fields that depend on it are
unknown for that pass, with a coverage note. Known limits:

- Only a database in WAL mode, as the supported providers use, is read. Another mode leaves its
  fields unknown, with a note.
- An answer is one commit, as SQLite would recover it at some moment of the read. It can be ahead
  of the provider's own readers, by a commit that is still being flushed or that then fails.
- With an empty log, a change and a change back to the same bytes within one tick of the file
  clock during one read is not seen; the next pass reads again.
- On Windows a provider that closes and reopens its database during a read may wait until the
  read ends. One that replaced its database by renaming a new file over it would fail for the
  length of a read; no supported provider does that.

## Provider homes

A home is where a provider keeps its sessions and settings, such as `~/.claude` or `~/.codex`.
TTAM finds them without configuration:

- the default homes: `~/.claude`, `~/.codex`, `~/.gemini/antigravity-cli`, `~/.cursor` and
  `~/.grok`. The Cursor IDE uses `~/.cursor` too, so it counts only once it holds the CLI's
  `cli-config.json` or `chats` folder;
- the homes that `CLAUDE_CONFIG_DIR`, `CODEX_HOME` and `GROK_HOME` select in TTAM's own
  environment;
- folders or links in your home whose name starts with a dot and holds `claude`, `codex` or `grok`,
  in lower case (`~/.*codex*`: `.codex-work`, `.codex2`, `.my-codex`), that hold a provider home: a
  Claude home has its own `.claude.json`, a Codex home a `config.toml`, `installation_id` or
  `sessions` folder, a Grok home an `auth.json`, `config.toml` or `sessions` folder. A backup of
  `~/.claude` is not taken for one, a copy of `~/.codex` or `~/.grok` is;
- the home of each running Claude Code, Codex and Grok process, from its environment, and of each
  `agy` process, from its arguments. Homes under a temporary folder are skipped: TTAM's own, and
  on Linux and macOS also `/tmp`, `/var/tmp` and on macOS `/var/folders`. Add one there explicitly
  to monitor it.

Provider specifics:

- **Claude Code** writes `sessions/<pid>.json`. In a crowded folder TTAM checks these files
  first for running processes whose environment identifies the home. The registration still has
  to match the process ID and start time. An incomplete scan cannot rule out another home.
- **Antigravity** has no variable that selects a home. The `agy` CLI always uses the default home.
  A host that runs `agy acp --gemini-dir <profile> --app-data-dir <dir>`, as T3 Code does, gives
  it the home `<dir>` beneath `<profile>`, a relative `<profile>` being in the process's home.
- **Cursor** has one home, `~/.cursor`, since the CLI keeps one sign-in per user; `--home` and
  `homes` do not apply. A CLI that keeps its chats elsewhere with `CURSOR_CONFIG_DIR` or
  `XDG_CONFIG_HOME` adds no home, and a coverage note names that folder.

**Labels.** Each home is labelled after its folder: `claude`, `claude-2`, `codex-work`. Only a
default home is named after the provider alone, such as `Claude Code`. Labels name storage
locations, not verified billing identities.

**Adding a home** that was missed, such as one where no agent runs right now: `--home
ID:LABEL=PATH` (repeat for more), such as `--home claude:work=/srv/accounts/claude-work`, or
`homes = { work = "/srv/accounts/claude-work" }` in the provider's table. Added homes come first
and keep their label. A label that reads as the default home, such as `default` or `codex`, is
kept for it, and two labels that would show as one account, such as `work` and `codex-work`, are
refused. A command-line home replaces a file home whose label would show as the same account.

**While TTAM runs:**

- A configured home, a default home and the one TTAM's own environment selects stay listed while
  their folder is missing, with a coverage note.
- Any other home goes once its folder is gone and the folder that held it is still there. It
  comes back when a running agent uses it again.
- When TTAM cannot tell, because the parent folder is gone too or cannot be looked at, as with a
  drive or share that went away, the home stays listed with a note and is not read meanwhile. Its
  rows leave the panes without ending and come back without starting again.
- A home known only from a running agent is listed while an agent uses it, and removed at the first
  complete scan that finds none, also when its folder cannot be looked at, as a temporary home
  deleted with its folder. Configure it to keep it listed. How its plan usage is asked is in
  [account usage](account-usage.md#a-home-found-from-a-running-agent).
- When an agent's environment cannot be read, a coverage note says how to add its home.
  For Claude Code, a registration in just one home can still tell TTAM where the session belongs.
  If a partial read of another home leaves that uncertain, the row leaves the panes without
  ending. It can return without a second `started` event or a new prompt.

Limits: at most 32 homes per provider are collected, and 16 per provider for account usage, with
a coverage note when there are more. A home is resolved once, when it first exists: a link
retargeted or a home moved while TTAM runs is followed only after a restart.

## A home that does not answer

A read that does not answer, such as a home on a network share that hangs or a credential store
that blocks, holds up the collection pass that makes it and every home after it. TTAM cannot
interrupt it, so it says what it waits for:

- After 5 seconds the live view's top bar and the browser page show `waiting 12 s for
  codex:spare`, the seconds counting up. In a narrow terminal this can shrink to `◌ 12s · C`.
  Press `C` on the dashboard for the stalled read, even during the first scan.
  `ttam query` and `ttam stream` write one `waiting` line
  (see the [JSON reference](json-schema.md#lines-ttam-query-and-ttam-stream)). The view keeps its
  last snapshot, and input and quit keep working.
- A one-shot command (`--once`, `--json`, `doctor`, `explain`, `usage`, `kill`) gives up after 30
  seconds: it prints `ttam: gave up after 30 s waiting for codex:spare` on standard error, exits
  with code 4 and has written nothing on standard output. `kill` then ends nothing; the time it
  waits for your answer does not count.
- TTAM does not recover by itself. Restart it once the home answers, or remove the home from the
  configuration.

The subject is a home as the coverage notes name it, or what else the pass reads, such as a file,
a saved sign-in, the process list or the configuration file. A step without a name reads
`a step after codex:spare`. Known limits:

- A long-running mode that hangs before its first view, page or line says nothing.
- A command that hangs while it writes its output says nothing and ends nothing.
- A laptop that slept during a read can look like a hang, so a one-shot command may give up once.

## Configuration

The file is `~/.ttam/config.toml` (`%USERPROFILE%\.ttam\config.toml` on Windows); `--config PATH`
picks another. It is optional, and only the [settings page](#settings-page) writes it. Unknown keys
are errors. Every key is optional; this shows the defaults, and the other keys commented out:

```toml
# interval_seconds = 3  # 0.25 to 60; the default is 3 on Windows and 1 elsewhere
theme = "auto"          # auto, dark, light or ansi
bell = false            # true rings the terminal's bell when a session waits for you or fails

[panes]                # shown at start; AGENTS always shows, DETAILS while a session is selected
plan = true
events = true
helpers = false
coverage = false

[layout]
order = ["plan", "agents", "details", "events", "helpers", "coverage"]      # top to bottom
priority = ["agents", "plan", "events", "details", "helpers", "coverage"]   # kept longest first
two_columns_width = 150      # terminal columns from which cards share a row in two columns
three_columns_width = 240    # and in three
stack_helpers_coverage = true
spacing = 1                  # extra spaces in every gap between columns: 0, 1 or 2

[usage]
# live = false                 # no live account queries
# keychain = false             # on macOS, read no sign-in from the login keychain
# requests = false             # no usage request of TTAM's own with a saved sign-in
# programs = false             # no provider program started for usage

# One table per provider: claude, codex, antigravity, cursor or grok.
[claude]
# usage = false                # no live account queries for Claude
# requests = false             # read no Claude sign-in; Claude Code answers, without resets
# programs = false             # start no Claude Code; Claude's usage service alone answers
# binary = "/absolute/path/to/native/claude"   # when it is not on PATH
# homes = { work = "/srv/accounts/claude-work" }

[codex]
# binary = "/absolute/path/to/native/codex"
# homes = { shared = "/srv/accounts/codex-shared" }

[antigravity]
# usage = false
# homes = { work = "/srv/accounts/work/antigravity-acp" }

[cursor]
# usage = false

[grok]
# usage = false
# homes = { work = "/srv/accounts/grok-work" }
```

`order` and `priority` each list all six panes once. The widths are between 40 and 1000, and
`two_columns_width` is at most `three_columns_width`. `spacing` widens the gaps of the session
table, HELPERS, DETAILS, the top bar and EVENTS. `--interval SECONDS` overrides
`interval_seconds` for one run, and the pane keys change what shows for the current run only.

### Settings page

Press `s` in the live view. Each setting shows its key as written in the file, its value, a short
description and `●` with the default when the value differs. Each provider has its own section.
Where space allows, the page also shows the file path and whether the file exists.

| Key | Action |
|---|---|
| `↑` `↓` `j` `k` | select a setting |
| Enter or Space | toggle a boolean or move an enumeration to its next value |
| Enter | edit a number (Left, Right, `-` and `+` step it), a `binary` path (empty unsets it) or a pane order (`K` and `J`, or Shift+Up and Shift+Down, move a pane) |
| `r` or Delete | reset to the default by removing the key, with the comment lines right above it |
| `s` or Esc | close the page |

The theme, `bell`, `[panes]` and `[layout]` apply once saved. `interval_seconds`, the `[usage]` keys
and the provider keys apply at the next start and are marked "restart to apply". A provider's
`homes` is shown but edited by hand. Command-line options still win for the current run, except
`--theme`, which a theme picked on the page replaces.

Saving starts when you accept a change. While **Saving** shows you can browse settings or
press Esc to return to the monitor. Wait for the save to finish before making another edit.
Press `q` to quit after a successful save. Any other navigation resumes monitoring. Press `q`
again or Ctrl+C to quit immediately and risk losing that change. A failed save keeps the draft.
If you left the page, the monitor keeps the failure on the dashboard. Close Help or any
open panel with Esc, then press `s` from the dashboard to see the error and retry.
A failed save while quitting closes Help and any panel so you can see the error.

TTAM checks each change with the rules it applies at start. The file is read
again, the one key is set or removed, and comments, key order and formatting elsewhere stay. The
result goes to a temporary file that is then renamed over the file, so a failed write never
leaves a truncated file. A hand edit made since start is kept. An invalid value, or a file that
cannot be read, parsed or written or would exceed 64 KiB, changes nothing and shows the error.
`--demo` shows the page and saves nothing.

## Ending a session

TTAM's one action is ending one agent session's own process. It never suspends, resumes, launches
or configures an agent. Every way to end a session shows what will end, waits for your
confirmation, and checks the exact process identity, PID and native creation time, immediately
before it acts. `--once`, `--json`, `--plain`, `doctor`, `explain`, `query` and `stream` never act.

### `ttam kill`

`ttam kill ID` takes a row ID, a session ID or a unique prefix of one, or a PID; a number is always
a PID.

1. It collects twice, since a cold first collection can miss workflow members.
2. On standard error it prints what will end: the agent's name, provider, project, PID and
   uptime, the subagents, workflow members or child threads that end with it, and how it stops.
3. It asks `Kill? [y/N]`; only `y` or `yes` confirms. `--yes` confirms without asking and prints
   the same facts on standard output. Without a terminal for input and standard error, and without
   `--yes`, it refuses before it collects.
4. It collects once more and acts only if the row still resolves to the same process with the
   same rows ending with it (a `/clear` meanwhile leaves another session on that process). Then it
   checks the PID and creation time again, acts and reports.

It exits non-zero when it refuses, is cancelled or fails. It refuses with `--demo` and with an
output mode flag.

**How a process stops.** On Linux and macOS TTAM sends SIGTERM, so the agent can exit cleanly,
and `--force` sends SIGKILL. A suspended agent receives SIGTERM only when it resumes, and the
confirmation says so; TTAM never resumes it. On Linux the signal goes through a pidfd (kernel 5.3
or later): where a sandbox or an old kernel blocks it, or `/proc` belongs to another PID
namespace, nothing is sent. On macOS it goes by the process's audit token: as it delivers the
signal, the kernel checks that the PID still belongs to the process TTAM checked and that this
process has not started another program since. It tells a new process on the same PID by a
counter of process starts, which could give a new process the old one's number again only after
about four billion starts on the Mac ([design notes](design.md#ending-a-process)). Where macOS
does not offer this, `x` and `ttam kill` refuse before they ask. Windows has only forced
termination.

### In the live view

When the latest snapshot has no End action, DETAILS says **cannot end** beside the PID.
The compact card keeps the warning ahead of the reason when only one fits.
Press `x` on a selected row in AGENTS to check again. TTAM shows why it refuses or opens
a dialog with the same facts as `ttam kill`. On Unix, `X` asks for SIGKILL. Only `y`
confirms, and only after the dialog has been on screen for 300 ms. Resizing the window restarts
that time once the whole dialog fits again. A `y` that arrives sooner, such as from a paste,
cancels. Every other key cancels, and no key reaches the dashboard meanwhile. A window too
small for every fact draws no dialog. The footer says so and any key cancels. TTAM
checks the latest available snapshot again after `y`. If the row disappears, becomes unsafe to
end or changes what the dialog showed, TTAM cancels. The result shows in the footer.

### In the browser view

When the current session offers End, DETAILS ends with **End session…** and, on Linux
and macOS, **Force end…**. These buttons stay available if the snapshot ages while the next
pass runs. Otherwise **Check if TTAM can end it…** checks the server's
latest snapshot. If TTAM refuses, it gives the reason above DETAILS. If it can proceed,
a dialog shows the same facts, with the focus on Cancel. The confirm button appears once the
dialog has been visible for 300 ms and takes only a press or key that began on it. No letter
key confirms.

On confirm, `ttam web` waits for a new snapshot, acts only if it still shows what the dialog
showed, and checks the PID and creation time again. The result shows above DETAILS, and the
terminal that runs `ttam web` prints a line such as `ttam web: ended pid 4242 (dev-72)`. A confirm
whose answer is lost is never sent again; the page says the result is not known.

The dialog guards against a mistake, not against a program that holds the link: such a program can
send the two requests itself, as `ttam kill --yes` skips the prompt (see
[who the link lets in](#who-can-use-the-link)). With `--demo` the dialogs open and confirming
does nothing.

### What it refuses

- an ID that matches nothing, or a prefix that matches several sessions; the candidates are listed;
- a subagent, workflow member or Codex child thread, which runs inside its parent's process: end
  the parent;
- a process that hosts other work: a Codex app server or another Codex server mode such as
  `mcp-server`, an `agy acp` server or worker, an `agy` process with another subcommand, or one
  process in which TTAM found several sessions;
- a Codex process whose ownership scan was incomplete in any home. A skipped writer lock,
  unreadable open file or session omitted at a limit could hide another thread on that process.
  On Windows, while any home has more than 256 Codex writer locks, TTAM cannot check them all
  in one pass and refuses to end any Codex process;
- a Codex command that could run a server. After an option TTAM does not recognize or a list of
  images, `exec` could be a value and a later word the command. In `codex --option exec app-server`,
  for example, TTAM refuses even if `--option` is a flag and `app-server` is the prompt;
- a Cursor CLI chat or a Grok session, since one such process can hold several and TTAM cannot
  prove at the moment it acts that it holds only the one shown;
- a row whose liveness is only reported, whose process identity, type or arguments are unknown,
  whose parent is not observed or could not be checked this cycle, or whose provider has a home
  that could not be looked at this cycle;
- PID 0 or 1, a PID above 2,147,483,647, this monitor or one of its ancestors, such as the agent
  whose shell runs `ttam`;
- a PID that is not a detected agent session, such as a helper;
- a session with no prompt seen.

## The browser view

`ttam web` shows the live view in a browser on the same machine, and its page can end a session.
It serves one page on `127.0.0.1`, on a port the system picks, and prints a link:

```text
TTAM web: http://127.0.0.1:49731/#token=<64 hex digits>&run=<64 hex digits>
This page can end sessions. Keep the link private.
Ctrl-C stops it.
```

It runs on Linux, macOS and Windows, takes the live view's options such as `--interval`, `--config`
and `--live-usage`, and refuses `--once`, `--json`, `--plain` and `--theme`. `ttam web --demo`
serves the synthetic demo, whose page ends nothing.

### The page

The page shows every pane, one under the other: PLAN, AGENTS, DETAILS while a session is chosen,
EVENTS, TIMELINE, which opens to the last hour, PAUSES, which opens to each pause in it, PROJECTS,
which opens to what each project did in it, RESOURCES, which opens to each host and helper, HELPERS
and COVERAGE, and HELP, which opens to the page's keys and the live view's states and terms.
`[panes]`, `[layout]` and the live view's keys do not change it. Each line says what the live view
says; the browser sizes the panes, and a narrow table leaves columns out in the live view's order. A
cut name, path or label shows in full when you point at it. A worktree goes by its own folder there
where the table is narrow, or where a session in another folder could look the same once the browser
cuts its folder and branch. When a limit would run out goes under its label where the live view
shortens it or leaves it out. The page is dark or light as the browser asks.

A click or tap on a PLAN block, or Enter or Space on its head, opens it to what the live view's
`U` panel says of that account and of live usage, and closes it again. A group line of the session
table carries its account's main limit and state where the line has room for it whole; on a phone it
has none, and PLAN above shows it.

Choose a session with the pointer, or with the arrow keys, PgUp, PgDn, Home and End and then Enter
or Space, to see its DETAILS; `w` chooses the next one shown waiting, or failed where none waits,
and Escape hides DETAILS. The filter stands above the sessions, and `/` goes to it. It finds what
the live view's filter finds. TIMELINE and PAUSES follow it, and the other panes stay about every
session. Enter goes on to the matches, and Escape clears the filter before it hides DETAILS.

A line of EVENTS, TIMELINE or PAUSES leads to its session, even when it is back at work. A click
shows DETAILS. The arrow keys move between live sessions, and Enter goes to the session's row with
as much of DETAILS as fits below it. `t` goes back to the line of TIMELINE and `W` to that of
PAUSES. An ended session has no link, nor in EVENTS one that the filter leaves out.

A pass runs only while a visible page asks for one, at `--interval`: a hidden or closed tab asks
nothing, and open pages share each pass. Ending a session is the page's one action: it cannot change
a setting or refresh usage. After Ctrl-C an open page says it cannot reach `ttam web` and keeps its
last rows, dated.

### The link and its token

The token and the fingerprint in the link are made for each run. The server gives no data to a
request without the token, and the page accepts only answers that carry the run's own mark, which
the fingerprint checks. So a program that takes the port after the run ends cannot pass as the run
to a tab of it with the link alone, and the link of an earlier run opens nothing. A program of
yours that asked for the mark while the run lived can
([the run's mark](design.md#the-runs-mark)). The page takes both values out of the address bar
and keeps them for that tab, so a reload stays open and a new tab needs the link again.

### Who can connect

`ttam web` answers a connection only when the system says its client end is your own user's, and
closes any other, also one whose owner cannot be named. It serves 16 connections at once, and
closes one that sends nothing for five seconds. Where the owner cannot be read, `ttam web` does
not start. What it proves differs by system:

- On Linux the kernel names the client socket's user, which must be yours.
- On Windows the system names the process that bound the client socket, which must run as your
  Windows user.
- On macOS the system names the process that last used the client socket. It must run with your
  user id and hold the client end of that connection when `ttam web` takes it.

A socket that is shared, or handed on after that, can let another user write on a connection that
was let in; ending a session still needs the token in the link and the page's confirmation, which
works once. This proves the user and nothing finer:

- on Windows a process of yours at a lower integrity level, such as a sandboxed one, passes, and
  an elevated and an unelevated process are not told apart;
- on macOS any process of yours passes that used the socket last and still holds it, not only the
  one that made it. A socket is refused when the process that used it last has closed its copy,
  as after it was handed to another process that has not used it yet, and so can be one held by
  a process with more than 8,192 descriptors when it lies past the ones the system lists. A
  browser uses each socket from the process that holds it;
- a relayed connection is judged by the relay's socket: a Windows browser that reaches `ttam web`
  in WSL 2 through WSL's localhost relay is answered only when that relay runs as your Linux user.

### Who can use the link

Anyone who can read the link while the run lives can see what the page shows and end your
sessions:

- any program of yours, which could also run `ttam kill`;
- a browser extension that can read the page, which then gains a way to end processes that it does
  not otherwise have;
- a program that a relay such as an SSH forward lets in, since the relay's user is the one checked;
- on Windows, a process of yours at another integrity level.

Keep the link private. On Windows `ttam web` does not start when it runs elevated, or when it
cannot tell, since an unelevated program that holds the link could then end elevated agents; run it
from a terminal that is not elevated. `--demo` ends nothing, so it starts also when elevated. The
[design notes](design.md#the-web-view) say in detail what guards the page and what does not.

## Account usage

TTAM asks each provider for each home's plan usage, at the least cost that stays true and never
with a prompt or a model turn: the provider's own usage endpoint with the home's saved sign-in
where it can, else the provider's CLI in a private, short-lived process.
[Account usage](account-usage.md) says when it asks, what it reads and sends, and how to turn it
off.
