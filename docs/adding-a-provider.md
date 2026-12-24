# Adding a provider

The path through the code for a new agent app, in the order the work goes. Each step names the
Grok CLI's files as the example to follow. Every path is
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
- `default_aliases`: home labels that read as the default home besides the ID, `default` and an
  empty label, such as the default home's folder name.
- `home_variable` and `default_home`: where its homes are. `DefaultHome::Only` gives a provider
  one home that `--home` cannot add to, as for the Cursor CLI, whose sign-in is one per user.
- `looks_like_home`: whether a folder is a home, by names only; nothing is opened.
- `executable`: the program that answers a usage query, or `None` when TTAM asks the provider's
  usage endpoint itself.
- `windows_base`: what a Windows process derives its default home from.
- `colour`: dark, light and ANSI values distinct from every other provider and state, and a
  letter for the golden frames' style maps.

Discovery (`homes.rs`) and the app's configuration tables (`crates/ttam/src/config/parse.rs`) are built
from the specs and need nothing more.

## 2. Sessions

Write `providers/<id>.rs` (Grok: `providers/grok.rs`) with a type that implements `Sessions`, and
return it from `sessions()` in `providers/mod.rs`. A pass calls `collect` once per provider with
all of its homes, and gets each home's rows and decisions keyed by home ID. `unowned` gives the
decision on a process of the provider that owns no row, which `ttam explain` shows, or `None`
when `collect` already decided on it. `forget` drops what is kept for a home that is no longer
listed.

- **Liveness.** A row is live only on evidence that a process runs the session now: for Grok, a
  Grok process that holds the session's `events.jsonl` open. A provider that keeps a folder per
  session and holds one file open needs no collector of its own: as a `HeldProvider` of
  `providers/held.rs`, like the Cursor CLI and the Grok CLI, it says where its sessions are and what
  their folders tell. Never infer a live session from a file's time, a PID file, a process name
  alone or a record that is not finished.
- **A prompt.** A session is a row only once TTAM has seen evidence that it started a prompt;
  until then its process is a helper. Add the provider's evidence to the table in the
  [guide](guide.md#what-counts-as-a-session).
- **Bounds.** Every read is bounded. For Grok, `providers/held.rs` bounds the sessions read and the
  length of each text and leaves out a JSON file that is too large, and `TAIL` in
  `providers/grok/events.rs` is how much of the end of the growing event log is read. A provider's
  SQLite database is opened only through `providers/database.rs`.
- **Unknowns.** A value the app does not record, such as context before the first turn ends, is
  `null`, never a guess.

## 3. Recognising its processes

`platform/classify.rs` decides what a process is. `platform/mod.rs` scans for processes, and
`platform/ending.rs` ends one.

- `plausible_provider_name` is the first filter: a process whose name it does not take is never
  looked at again. Nothing fails to compile when a name is missing here, so add every name the
  app's processes run under, with the `.exe` spelling for Windows, and add them to the test
  `prefilter_keeps_supported_runtimes_and_truncated_infrastructure_names`.

Each of the following is a `match` the compiler points to:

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
- **The usage service**, `<id>_usage.rs` (Grok: `grok_usage.rs`): a `Service` of `token_usage.rs`
  with the one fixed address as an `Origin`, the request and the answer read into `UsageWindow`s,
  and the provider's `Words` for each failure. The `Reader` there does the asking for every
  service, with a token only of the account that the sign-in check saw.
- **The arms to fill:** in `live_usage.rs`, `Reader` with `Reader::of`, `Reader::ask` (which
  finds the sign-in), `Reader::words` and the test transport in `Reader::through`; in its
  modules, `source_name` (`live_usage/attempt.rs`) and the order of routes in `route::next`
  (`live_usage/route.rs`); the kinds of route that ask it in `LiveQuery::asks` (`settings.rs`);
  `saved` and `read_bound` in `sign_in.rs` (the check at each pass that notices another account);
  and `Words::of` in `token_usage.rs`.

For a provider whose own program answers, as for Claude Code and Codex, `Spec.executable` names
it, `live_usage/program.rs` gets an `Executable` and how it is found and started, and
`live_usage/exchange.rs` what is said to it and how its answer is read. The program runs in a
private process that never sends a prompt, and its process carries TTAM's mark
(`TTAM_USAGE_QUERY=1`) so that it is never taken for a session.

For a usage cache the provider writes, `reader` in `account_usage.rs` reads it passively. Either
way `empty` there names the source of an entry with no reading, as Grok's
`no local Grok usage cache`.

PLAN needs the same answer in two places: whether the provider's accounts have account-wide
five-hour and weekly windows. In the app's crate it is an arm of `own_periods` in
`crates/ttam/src/ui/plan.rs`; for the browser view it is the `ACCOUNT_WIDE` set in `web/plan.js`,
which no compiler checks. Where the two differ, the page's PLAN disagrees with the terminal's.

## 5. Fixtures, samples and schemas

- **Fixtures** are built by hand from invented values in the layout the app writes, such as
  `providers/grok/fixture.rs`. Nothing of a real session, account or machine goes in
  one. The debug toolkit in `tools/debug/` writes sanitised captures to learn a case's shape;
  a capture is never a fixture.
- **The demo** gives the golden frames and the web page the provider's colour. The standard
  sessions are in `demo/agents.rs`, the readings in `demo/accounts.rs` and the homes and
  surface evidence in `demo.rs`. For a provider outside the standard demo, see
  `with_providers_at` in `demo/variants.rs`.
- **The samples** come from an invented machine. Under `wire/samples/`, add a home in
  `world.rs`, its processes in `world/processes.rs`, the provider's steps in `world/script.rs`
  and the records they write in `world/script/records.rs`. Give the reader its place in
  `world/monitor.rs` and the provider's answers to usage queries in `world/accounts.rs`.
  Describe the result under [Recorded conversations](json-schema.md#recorded-conversations).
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

The rules of `AGENTS.md`'s "Product", as the steps above apply them. A review stops a provider
that shows a live agent on weak evidence, puts anything of a real session into a fixture, lets a
token out of the request it serves, or ends a session TTAM cannot prove.
