# TTAM

If the git-ignored `local/AGENTS.md` exists, read it first: it holds this checkout's own setup.

TTAM is a terminal monitor for local coding agent sessions, written in Rust. The name TTAM, the
command and repository `ttam`, the subtitle "Your coding agents at a glance" and the publisher
TumbleToad are the owner's decision. Inside the app it is TTAM or Agent Monitor. These notes are
for people and coding agents alike.

## What to read
- The code and its tests. They are the source of truth for how things work.
- `README.md`: what TTAM is, how to install and run it, what it reads and sends, and links. It
  stays short; detail goes to the guide.
- `docs/guide.md`: what a user sees, configures and can rely on.
- `docs/account-usage.md`: when and how TTAM asks each provider for account usage.
- `docs/design.md`: what the code cannot say. Mostly facts about how each provider behaves, with
  the version and date they were observed.
- `docs/json-schema.md` and `schemas/`: the JSON wire contract.
- `docs/embedding.md`: TTAM Core for the author of an app that embeds it.
- `docs/adding-a-provider.md`: the path through the code for a new agent app.
- `docs/planning/`: what is planned and not yet built.

## Product
- One Rust codebase: the core (`crates/ttam-core`, the collector, with the program `ttam-core` for
  an app that embeds it) and the app built on it (`crates/ttam`), with the entry points `ttam`
  (terminal), `ttam explain` (why a session is shown, hidden or unknown), `ttam kill` (end one
  session's process after confirmation), `ttam query` and `ttam stream` (the JSON Lines machine
  interface) and `ttam web` (the browser view, which can end a session).
- `ttam-core query`, `ttam query` and `ttam stream` are the public machine interface: their lines
  are what another app is promised, and the Rust library is not. Keep them generic: no logic for
  one particular consumer.
- TTAM strives to support Linux, Windows and macOS (Apple silicon) fully. Sessions of Claude Code,
  Codex, Antigravity, the Cursor CLI and the Grok CLI, hosted, nested and workflow agents
  included, and the plan usage of Claude, Codex, Antigravity, Cursor and Grok accounts.
- Monitoring first, with deliberate management actions. Ending a session is the first action.
  Every action needs explicit user confirmation, verifies the exact process identity (PID plus
  native creation time) immediately before it acts, and never runs from a passive mode (`--once`,
  `--json`, `doctor`, `explain`, `query`, `stream`) or from `ttam-core`. Launching agents,
  approval controls, hooks and agent configuration edits stay out unless the owner decides
  otherwise.
- What is shown must be true. Identity, liveness, activity and historical metadata are distinct.
  Never infer a live agent from an mtime, a stale PID file, a process name alone, unfinished
  metadata or an open spawn edge. Show unknowns and coverage diagnostics when evidence is missing.
  Cumulative usage is never current context, and context capacity stays unknown without a
  recorded source.
- Local by default: no telemetry, no daemon and no model calls, and TTAM writes nothing to an
  agent's files. The only network listener allowed is the explicit foreground `ttam web`, bound to
  127.0.0.1 with a token.
- Live usage asks the provider, at the least cost that stays true. Where TTAM can read a home's
  saved sign-in and tie it to the home's account, it calls that provider's own usage endpoint at
  a fixed address. Otherwise the provider's own executable answers in a private short-lived
  process that never sends a user message and never connects to a running agent; the same
  process may be started only so that the provider renews an expired sign-in, and its answer is
  then not used. A token serves only those requests: it is never written, refreshed, logged,
  stored, shown or put into JSON output. One-shot modes query only when asked, and usage queries
  can be turned off, as a whole and per provider.

## Design
- Top info bar: generous gaps between items, with labels dim and values coloured.
- Colours are vibrant and distinct, on many elements: model, output deltas, CPU, usage and more.
- Context column: tokens, percentage and output delta, for example `59k 6% +3.4k`.
- Agents pane columns, in exactly this order: STATE, SURFACE, AGENT, PROJECT, MODEL, CONTEXT,
  LAST ACTIVITY, UP, CPU, MEM, PID. The surface has its own column and never joins the agent
  name. The golden frames in `crates/ttam/tests/fixtures/frames/` are the reference for the
  current look.

## How we work
- Build the best solution you can defend. When a document, a rule, a comment, a test or existing
  code stands in the way of a better product, say so. Change it when it is yours to change.
  Propose it in your pull request when it is outside your task, also for code written earlier.
- Build it finished: the design and architecture of the finished product, not a first version to
  polish later. Finished is not more: build fewer things and finish each.
- Test lean. A check runs where and when it is most likely to find a defect, and nowhere twice. A
  test is fast and proves one behaviour, and assumes no time, quiet machine or tool version.
- Fix the cause. A workaround with a comment that explains it is still a defect.
- When a mistake keeps coming back, make it impossible, or make a type, a clippy lint or a test
  catch it. A written rule is the last resort.
- When a second review finds more of the same kind of defect, change the design. After a second
  failed fix, ask whether the feature or the cleverness is needed at all.
- Fewer concepts, fewer settings, fewer warnings. Before you add one that a user meets, ask who
  it helps and what it costs everyone else.
- Until 1.0.0 nothing is kept for backwards compatibility: no legacy code, fallbacks or old
  paths. Remove what is replaced. From 1.0.0 on, compatibility holds within a major version.

## Writing things down
- Behaviour lives in code and tests. Do not describe in a document what the code already says.
- Write prose for what code cannot say: an observed fact about a provider (with its version and
  date), a promise to the user, a limit, or how something should look and feel. One place per
  fact, current state only, no history.
- A comment says why, when the code cannot: an invariant, a provider quirk, a constraint that is
  not obvious. No history and no restating the code. Remove comments that fail this in the files
  you touch.
- A test checks behaviour a user or a consumer of the JSON depends on, and survives a refactor
  that keeps that behaviour. A test that pins a detail of the implementation or a rule that no
  longer makes sense holds the product back: change or remove it and say so in the pull request.
  Never weaken a test to hide a real defect.

## Engineering
- Input and rendering stay responsive independently of collection. Bound reads, caches, discovery
  and SQLite work.
- Preserve the user's terminal state on normal exits, errors and panics.
- CPU and memory of a shared process are counted once, never once per session.
- JSON output is a wire contract. A field or enum change updates the schema, the reference and
  the samples (`TTAM_BLESS=1 cargo test json_samples`) in the same change. Every integer stays
  within JavaScript's safe range. Identities that might not fit are decimal strings.
- An integration test starts `ttam` or `ttam-core` only through `ttam_core::test_support::isolated`,
  which keeps it to the test's own homes and out of the developer's environment.
- The debug toolkit in `tools/debug/` probes raw sources and writes sanitised captures. A capture
  is local diagnostic material. A committed fixture is rebuilt by hand from invented values.
- Measure performance on the release build and say which OS it ran on.

## Verify and merge
- CI (`.github/workflows/check.yml`) checks every push to a pull request, drafts included, and
  every push to main, on Ubuntu and Windows: after `npm ci --ignore-scripts`,
  `cargo fmt --all -- --check`, `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `cargo test --workspace --locked --all-targets` (`cargo test -p ttam --locked --all-targets`
  for pull requests verified to change only the page in `web/`, apart from `api.schema.json`, or
  Rust files in the app's `src`, `tests` or `examples`, outside fixtures, optionally with app
  golden frames, `README.md`, `docs/guide.md` or `docs/planning/roadmap.md`), on Linux
  `python3 scripts/terminal-smoke.py`
  (real PTY input, resize, quit, terminal restoration and a closed terminal), and the self-tests
  of `tools/debug/`.
  With Node on PATH, `cargo test` also type-checks the web page and runs its tests; without Node
  those are skipped. `node scripts/web-smoke.mjs` (the web page in a headless Edge or Chrome with
  a temporary profile) runs on every push to main, and on a pull request that touches the web
  page, its server, theme, cells or tests, the demo, the browser check, the dependencies, the
  toolchain or `check.yml`. A push to main makes the release build (`cargo build --locked
  --release`) and checks its page and terminal; a pull request checks the binary `cargo test` built.
- On macOS, `.github/workflows/check-macos.yml` runs clippy and the tests on a pull request that
  touches `crates/ttam-core/src/platform/`, a sign-in reader, the web server, the dependencies or
  the toolchain, and on every push to main also the release build, the browser check and the
  terminal check. It is not a required check.
- The job `all checks` passes only when every check passed, and it is the one check main
  requires. A pull request merges when CI is green; no local run of the suite is needed.
- Every pull request is squash-merged: its title becomes the commit's subject and its body the
  commit's message.
- Each push to main uploads the release binaries its runs built, as the artifacts `ttam-Linux-X64`,
  `ttam-Windows-X64` and `ttam-macOS-ARM64`, and the core's program `ttam-core` as
  `ttam-core-Linux-X64`, `ttam-core-Windows-X64` and `ttam-core-macOS-ARM64`.
- `.github/workflows/release.yml` makes a GitHub release from a pushed version tag (`v` and
  `Cargo.toml`'s version, on a commit on main): an archive of `ttam` and one of `ttam-core` for
  each platform, the JSON contract and `SHA256SUMS`. It rehearses it without publishing on a pull
  request that touches the packaging, the dependencies or the toolchain, and by hand.
- A UI change shows its evidence: rendered, populated frames at several sizes
  (`cargo run --example render_frames`, `scripts/ui-review.ps1`), looked at, and compared by an
  independent reviewer. After an intended change, refresh the golden frames
  (`TTAM_BLESS=1 cargo test golden`) and review the diff.
- Substantial changes get an independent review before merging.
- Work on branches and merge through pull requests. Name the files in every commit: never
  `git add -A`.

## Never
- push directly to main or rewrite published history;
- commit real transcripts, session data, databases, credentials, private paths, machine or
  personal facts, or names of real people, employers or customers. Tests use synthetic fixtures;
- publish packages or change the repository's visibility without the owner's decision;
- run a termination against a real process in tests. Tests stop only processes they started;
- make, move or delete a release tag, except on the owner's word.
