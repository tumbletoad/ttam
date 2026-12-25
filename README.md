# TTAM

**Your coding agents at a glance.** A lightweight terminal monitor by
[TumbleToad](https://tumbletoad.com).

TTAM shows the coding agent sessions running on your machine: Claude Code, Codex, Antigravity, the
Cursor CLI and the Grok CLI, with their subagents and workflow members, what each is doing, its
model and context, and the CPU and memory of its process. It also shows how much of each account's
plan is left, for Claude, Codex, Antigravity, Cursor and Grok. It runs beside the agents, also
beside hosts such as T3 Code, and needs nothing installed into them.

An app of your own can use the same: TTAM Core, the program `ttam-core`, finds the sessions and
plan usage and answers in JSON Lines. See [TTAM Core in your app](docs/embedding.md).

TTAM is an early alpha (0.x): see [Versioning](#versioning).

```text
  ◆    agents 12    working 7    waiting 2    failed 1    suspended 1    subagents 5    ● 08:30:00
 ╭ AGENTS ───────────────────────────────────────────────────────────────────────────── W pauses ─╮
 │ last hour · 12 sessions worked 3h18 · waited 50m            ▁██▄▄█▄▄▁▄█▁▄▄▄▄                   │
 │ 1+ working 1h · 2+ at once 1h · peak 5                      ████████████████                   │
 │ STATE           AGENT                   CONTEXT      LAST   60m          now   WORKED   WAITED │
 │ ────────────────────────────────────────────────────────────────────────────────────────────── │
 │ ▍CLAUDE CODE   5 sessions                      week  36% 2d18h  ● 0m                           │
 │ ○ idle          dev-72                   646k  65%    12h   ▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁        0        0 │
 │ ‖ suspended     notes                     12k   6%   2h00   ║║║║║║║║║║║║║║║║        0        0 │
 │ ⠦ working 26m   ttam-ui                  182k  18%     3s   ▆▆◆▆▁▆▆▆◆▆▆▆▆▆▆▆      46m      10m │
 │ … quiet         ├─ general-purpose ·…     41k   4%    18m            ▆▆……………       7m        0 │
 │ ⠼ working 10m   └─ Explore · Audit r…     64k   6%     1s                ▆▆▆      10m        0 │
 ╰───────────────────────────────────────────────────── t hide timeline · U usage · 1–13 of 21 ↓ ─╯
 ╭ RESOURCES · all 10 hosts + 5 helpers · CPU 38.6% · MEM 3.1G ───────────────────────────────────╮
 │   CPU↓   CPU SHARE   MEM   RECENT CPU  PEAK CPU   PID PROVIDER    PROCESS                      │
 │  23.4% ━━━━━━  61%  412M ▂▂▃▆▅▄▆█▆▅▄▅     40.0% 41230 Claude      ttam-ui · T3 Code            │
 │   6.8% ━━━━━━  18%  220M      ▁▂▃▂▂▂▂      9.0%  7801 Codex       API documentation · T3 Code  │
 │   4.6% ━━━━━━  12%  270M       ▁▂▂▂▂▂      6.2%  8810 Antigravity Port the tile cache to Rust  │
 ╰ R focus ───────────────────────────────────────────────────────────────────────── 1–3 of 15 ↓ ─╯
  q quit  ↑↓ select  w waiting  / filter  p e r h c panes  E events  s settings  ? help   C 2 gaps
```

Press `t` to hide the timeline and make room for more session columns. Press `R` to explore
processes in RESOURCES. Try `ttam --demo` with synthetic sessions.

## Install

From the [releases](https://github.com/tumbletoad/ttam/releases), download the archive for your
system and the release's `SHA256SUMS` into one folder: `ttam-<version>-linux-x64.tar.gz` or
`-linux-arm64.tar.gz`, `-darwin-arm64.tar.gz` (macOS on Apple silicon) or `-win-x64.zip`. Before
you unpack it, check it there against `SHA256SUMS` and, with the
[GitHub CLI](https://cli.github.com), that this repository's release workflow built it from the
release's tag.

Linux and macOS:

```sh
archive=ttam-<version>-linux-x64.tar.gz    # or linux-arm64, or darwin-arm64 on macOS
sha256sum --ignore-missing -c SHA256SUMS   # on macOS: shasum -a 256 --ignore-missing -c SHA256SUMS
gh attestation verify "$archive" --repo tumbletoad/ttam \
  --signer-workflow tumbletoad/ttam/.github/workflows/release.yml --source-ref refs/tags/v<version>
tar -xzf "$archive"
```

Windows, in PowerShell (the second line prints `True`):

```powershell
$zip = "ttam-<version>-win-x64.zip"
(Get-FileHash $zip).Hash.ToLower() -eq ((Select-String -Path SHA256SUMS -SimpleMatch "  $zip").Line -split ' ')[0]
gh attestation verify $zip --repo tumbletoad/ttam `
  --signer-workflow tumbletoad/ttam/.github/workflows/release.yml --source-ref refs/tags/v<version>
Expand-Archive $zip -DestinationPath .
```

Then put `ttam` (`ttam.exe` on Windows) from the unpacked folder on your PATH. It needs nothing
else: no Python, Node, daemon or Rust toolchain. The macOS binary is not signed yet: if a browser
downloaded the archive, run `xattr -d com.apple.quarantine ttam-<version>-darwin-arm64/ttam` once.

The Linux archives need glibc 2.28 or later (Debian 10, Ubuntu 20.04, RHEL 8 and later).
`linux-arm64` is built and tested in CI but was not checked against a real agent app.

Or build from this repository, with Rust 1.99 or later (pinned in `rust-toolchain.toml`) and a C
toolchain for the bundled SQLite:

```sh
cargo install --path crates/ttam --locked
```

## Run

```sh
ttam                 # the live view
ttam --demo          # the live view with synthetic sessions, reading no agent data
ttam --once          # one plain snapshot
ttam usage           # how much of each account's plan is used
ttam explain [ID]    # why each session is shown, left out or unknown
ttam doctor          # what TTAM can detect here, and its coverage gaps
ttam kill ID         # end one session's process, after you confirm
ttam web             # the live view in a browser on this machine
ttam --json          # one JSON snapshot; ttam query and ttam stream serve other programs
```

## Keys

| Key | Action |
|---|---|
| `↑` `↓` `j` `k`, PgUp PgDn, Home End | select a session; DETAILS shows it |
| `w` | select the next session shown waiting, or failed where none waits |
| `W` | pauses in the last hour and how long sessions waited together |
| `Enter` | full details of the selected session |
| `/` | filter |
| `p` `e` `r` `h` `c` | show or hide PLAN, EVENTS, RESOURCES, HELPERS, COVERAGE |
| `E` | all events, and from one to its session. Tab switches between events and pauses |
| `U` | every usage window with its source |
| `R` | focus RESOURCES, Tab to switch between CPU and memory |
| `P` | what each project did in the last hour, and by which sessions |
| `C` | all coverage notes, gaps first |
| `t` | show or hide what each session did in the last hour |
| `u` | refresh account usage now |
| `s` | settings page |
| `x` / `X` | end the selected session's process / force it |
| `?` | help |
| `q`, Ctrl-C | quit |

## What it reads and what it sends

- **Your agents' files, read only.** TTAM reads session registrations, transcripts and databases,
  and T3 Code's thread state. It writes nothing to them, takes no lock on them, installs no hooks
  and edits no agent configuration.
- **The Git branch.** Of each session's project folder TTAM reads which branch its repository has
  checked out, from Git's own files and without running `git`.
- **Running processes.** It reads each agent process's identity, arguments, CPU, memory and
  environment, and of T3 Code's processes all but the environment. Of an environment it keeps only
  the variables that name its provider home and TTAM's own mark for its usage queries; nothing
  else of it is kept, shown, logged or written.
- **Saved sign-ins, for plan usage only.** For Claude, Antigravity, Cursor and Grok, TTAM reads
  the access token that the provider's CLI saved, and of Codex's sign-in only the account ID. A
  token serves TTAM's usage request alone: it is never refreshed, written, logged, stored, shown
  or put into JSON output. On macOS the sign-ins in the keychain are read through Apple's own
  tool, unless `--no-keychain` or `[usage] keychain = false` turns that off.
- **The network.** The live view, the browser view and `ttam usage` ask each provider's own usage
  endpoint at a fixed address, or run the provider's own CLI in a private, short-lived process
  that never sends a prompt. TTAM's own requests go to no other host, and it sends no model turn
  and no telemetry. A CLI it starts does its own startup work: its logs, caches and sign-in and,
  for Codex, configured app-scoped MCP servers. Other one-shot modes ask only when told to. Turn it
  off with `--no-live-usage`, per provider, or per kind with `--no-usage-requests` and
  `--no-usage-programs`.
- **One listener.** Only `ttam web` listens, on `127.0.0.1`, for a link with a token made for the
  run.

TTAM writes one file of its own, `~/.ttam/config.toml`, and only when you change a setting on its
settings page. Details: [what TTAM reads](docs/guide.md#what-ttam-reads) and
[account usage](docs/account-usage.md).

## Ending a session

TTAM monitors first. Its one action is ending an agent session's own process: `ttam kill ID`, `x`
in the live view, or **End session…** in the browser view. Each shows what will end and waits for
your confirmation, then checks the exact process (PID and creation time) again right before it
acts. It refuses a process it knows to host other sessions, a subagent inside its parent, and
anything it cannot verify; [what it refuses](docs/guide.md#what-it-refuses) says what a scan can
miss.

## Platforms

TTAM supports Linux, Windows and macOS (Apple silicon). Cursor CLI and Grok CLI sessions are
observed on Windows and macOS only. On macOS TTAM shows the sessions of every agent app it knows,
ends those it can check and serves `ttam web` as on the other systems; it never ends a Cursor CLI
or Grok CLI session. The default collection interval is 1 second on Linux and macOS and 3 seconds
on Windows, where asking which process holds a file costs more.

## Documentation

- [Guide](docs/guide.md): the view, what counts as a session, provider homes, configuration and
  the settings page, ending a session and the browser view.
- [Account usage](docs/account-usage.md): when TTAM asks each provider, what it reads of a saved
  sign-in and what it sends, per provider, and `ttam usage`.
- [JSON reference](docs/json-schema.md): `--json`, `explain --json`, `usage --json` and the lines
  of `ttam query`, `ttam stream` and `ttam-core query`, with the schemas in [schemas/](schemas/).
- [Design](docs/design.md): how each provider behaves, as observed, with its version and date.
- [TTAM Core in your app](docs/embedding.md): the program `ttam-core` for an app that embeds TTAM.
- [Adding a provider](docs/adding-a-provider.md): the path through the code for a new agent app.
- [Roadmap](docs/planning/roadmap.md).
- [AGENTS.md](AGENTS.md): how to build, test and contribute, for people and coding agents.

## Versioning

TTAM uses semantic versioning from its first prerelease, 0.1.0-alpha.1. Until 1.0.0 a release can
change commands, the configuration file and the JSON output without keeping the old form; the
JSON's `schema_version` says which shape is printed. From 1.0.0 on, compatibility holds within a
major version.

MIT licensed. Contact: rens@tumbletoad.com.
