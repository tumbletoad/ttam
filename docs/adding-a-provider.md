# Adding a provider

The path through the code for a new agent app, in the order the work goes. The Grok CLI is the
newest provider in the tree: each step names its files as the example to follow. Every path is
under `crates/ttam-core/src/` unless it says otherwise. The compiler finds most of the work: a new
variant of `Provider` breaks every exhaustive `match` that must say something about it.

Before any code, observe the app: which files it writes for a session, which process holds what,
what proves a prompt, where it keeps its sign-in and what its own clients ask for usage. Each
fact goes into [the design notes](design.md) with the app's version, the system and the date. A
provider is added only as far as its sessions and limits can be observed truthfully.

## 1. The table entry

`providers/mod.rs` holds one `Spec` per provider and the `providers!` list that makes the
`Provider` enum, its order and its specs from one place. Add a line to the list and a `Spec`:

- `id`: the JSON value, the prefix of home IDs, and the name in options and configuration tables.
  A new value of the open `Provider` enum is an addition, not a breaking change.
- `label`, `product` and `title`: the names the views show.
- `home_variable` and `default_home`: where its homes are. `DefaultHome::Only` gives a provider
  one home that `--home` cannot add to, as for the Cursor CLI, whose sign-in is one per user.
- `looks_like_home`: whether a folder is a home, by names only; nothing is opened.
- `executable`: the program that answers a usage query, or `None` when TTAM asks the provider's
  usage endpoint itself.
- `windows_base`: what a Windows process derives its default home from.
- `colour`: dark, light and ANSI values distinct from every other provider and state, and a
  letter for the golden frames' style maps.

Discovery (`homes.rs`) and the app's configuration tables (`crates/ttam/src/config.rs`) are built
from the specs and need nothing more.

## 2. Sessions

Write `providers/<id>.rs` (Grok: `providers/grok.rs`) with a type that implements `Sessions`, and
return it from `sessions()` in `providers/mod.rs`. A pass calls `collect` for each home, which
gives each home's rows and decisions; `unowned` gives the one decision on a process of the
provider that owns no row, which `ttam explain` shows; `forget` drops what is kept for a home
that is no longer listed.

- **Liveness.** A row is live only on evidence that a process runs the session now: for Grok, a
  Grok process that holds the session's `events.jsonl` open. A provider that keeps a folder per
  session and holds one file open uses `providers/held.rs`, as the Cursor CLI and the Grok CLI do,
  with its own `Layout`. Never infer a live session from a file's time, a PID file, a process
  name alone or a record that is not finished.
- **A prompt.** A session is a row only once TTAM has seen evidence that it started a prompt;
  until then its process is a helper. Add the provider's evidence to the table in the
  [guide](guide.md#what-counts-as-a-session).
- **Bounds.** Every read is bounded in bytes, entries and time, as the constants at the top of
  `providers/grok.rs` are. A provider's SQLite database is opened only through
  `providers/database.rs`.
- **Unknowns.** A value the app does not record, such as context before the first turn ends, is
  `null` with a note, never a guess.

## 3. Recognising its processes

`platform/mod.rs` decides what a process is. Each of these is a `match` the compiler points to:

- `provider_for_process`: the provider by the executable (Grok: `grok::is_executable`). This is a
  candidate only, never evidence of a session.
- `owner_process`: which arguments make the CLI that may hold a session, a host or server, or
  unknown (Grok: `grok::mode`); and `mode_from_arguments`, whether TTAM tells them apart itself.
- `process_label`: what a process is called under HELPERS and in `ttam kill` (Grok:
  `grok::label`).
- `read_provider_home`: the process's home, by its `home_variable`, else the default home, or
  from its arguments as for Antigravity.
- whether its launcher names the session's surface, as for an ACP server that a host started.
- `refusal_by_arguments_now`: whether ending reads its arguments again just before it acts.

How each system lists a process's open files is in `platform/linux.rs`, `platform/macos.rs`,
`platform/windows.rs` and `platform/open_files.rs`; a new provider uses them as they are.

**Ending a session.** `check_row` in `kill.rs` decides whether a row of the provider can be ended.
Refuse, with a `Refusal` that says why and what to do instead, unless TTAM can establish at the
moment it acts that the process holds only the session shown. Grok and the Cursor CLI refuse.

## 4. Account usage, where the provider offers evidence

Plan usage is added only where the provider has a source that names the account: a cache it
writes, an answer of its own program, or the usage endpoint its own clients ask. Every provider in
the tree has a usage route, so `Reader::of` in `live_usage.rs` has no arm for one without; a
provider without usage needs that choice first, proposed in its pull request.

For a request with the home's saved sign-in, as for Grok:

- **The sign-in reader**, `<id>_sign_in.rs` (Grok: `grok_sign_in.rs`): where the sign-in is, read
  bounded into a buffer that is zeroed (`secret.rs`), taking only the access token, its expiry and
  what names the account, hashed at once. It reads nothing when a variable or setting may make
  the app sign in with something else, and says why. On macOS a sign-in in the login keychain is
  an `Item` in `keychain.rs`.
- **The usage reader**, `<id>_usage.rs` (Grok: `grok_usage.rs`): the one fixed address as an
  `Origin`, the request through `http.rs`'s `Client`, the answer read into `UsageWindow`s, and the
  provider's `Words` for each failure.
- **The arms to fill:** `Reader` and `Reader::of` and `source_name` in `live_usage.rs`, `saved`
  and `read_bound` in `sign_in.rs` (the check at each pass that notices another account), and
  `Words::of` in `token_usage.rs`.

For a provider whose own program answers, as for Claude Code and Codex, `Spec.executable` names
it and `live_usage.rs` gets an `Executable` and its exchange. The program runs in a private
process that never sends a prompt, and its process carries TTAM's mark (`TTAM_USAGE_QUERY=1`) so
that it is never taken for a session.

For a usage cache the provider writes, `reader` in `account_usage.rs` reads it passively, with
the source the entry names. A provider without one gets its arm there all the same, as Grok's
`no local Grok usage cache`.

The PLAN pane needs one arm in the app's crate: `own_periods` in `crates/ttam/src/ui/plan.rs`,
which says whether the provider's accounts have account-wide five-hour and weekly windows.

## 5. Fixtures, samples and schemas

- **Fixtures** are built by hand from invented values in the layout the app writes, such as the
  `fixture` module of `providers/grok.rs`. Nothing of a real session, account or machine goes in
  one. The debug toolkit in `tools/debug/` writes sanitised captures to learn a case's shape;
  a capture is never a fixture.
- **The demo** (`demo.rs`) has arms for every provider; a demo session gives the golden frames
  and the web page the provider's colour.
- **The samples** come from the invented machine in `wire/samples/world.rs`: add a home there,
  with what the provider answers a usage query, and describe it under
  [Recorded conversations](json-schema.md#recorded-conversations).
- **The schemas.** Add the value to the `Provider` enum in
  [schemas/snapshot-v8.schema.json](../schemas/snapshot-v8.schema.json) and to the provider lists
  of [the JSON reference](json-schema.md), then regenerate the web page's types with
  `npm run wire`.
- **Bless and review the diff:** `TTAM_BLESS=1 cargo test json_samples`,
  `TTAM_BLESS=1 cargo test golden` and `TTAM_BLESS=1 cargo test --locked --lib web_cells`.
- Tests that list every provider, such as those in `providers/mod.rs` and
  `crates/ttam-core/tests/program.rs`, list the new one.

## 6. The documents

- [The design notes](design.md): a section for the provider with every observed fact, its app
  version, system and date.
- [The guide](guide.md): its sessions and known limits, its surface, its evidence of a prompt and
  its configuration table.
- [Account usage](account-usage.md): its row in the table of endpoints and a section on what is
  read and sent.
- [The README](../README.md) and `AGENTS.md`'s "Product": the provider in their lists.
- [The roadmap](planning/roadmap.md): what was not observed yet.

## What a review holds it to

- **No live agent from weak evidence:** never from a file's time, a stale PID file, a process name
  alone, an unfinished record or an open spawn edge. What is not known shows as unknown.
- **Nothing of a real session** in a fixture, a sample, a test, a log or a document.
- **A token is never shown:** never refreshed, written, logged, stored, shown or put into JSON,
  and only sent to the provider's fixed address.
- **Ending stays strict:** a row is ended only after confirmation, by PID plus native creation
  time read again just before acting, and only when TTAM can prove what the process holds.
- **The JSON contract:** schema, reference and samples change together.
