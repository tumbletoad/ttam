# TTAM Core in your app

TTAM Core finds the coding agent sessions running on a machine and reads how much of each
account's plan is left, for an app of yours that shows or uses them. Your app starts its program,
`ttam-core`, as a child process by its path and talks JSON Lines with it over standard input and
output: it asks for a snapshot and gets one. It is the same collector the app `ttam` runs, and its
lines are those of `ttam query`.

- [Get it and check it](#get-it-and-check-it)
- [The conversation](#the-conversation)
- [The arguments](#the-arguments)
- [What it reads, what it sends, what it never does](#what-it-reads-what-it-sends-what-it-never-does)
- [Versions](#versions)
- [Test your side without agents](#test-your-side-without-agents)
- [What it is not](#what-it-is-not)

## Get it and check it

Each [release](https://github.com/tumbletoad/ttam/releases) holds, beside the app's archives
`ttam-<version>-<platform>`, the core's: `ttam-core-<version>-<platform>.tar.gz` for `linux-x64`,
`linux-arm64` and `darwin-arm64` (macOS on Apple silicon), and `ttam-core-<version>-win-x64.zip`.
Each holds one folder of the same name with the program `ttam-core` (`ttam-core.exe` on Windows),
`LICENSE` and `THIRD-PARTY-LICENSES.txt`.

Check an archive as the README's [Install](../README.md#install) checks the app's, with the core's
archive name in its place: against the release's `SHA256SUMS`, and with `gh attestation verify`
that this repository's release workflow built it from the release's tag. What the README says of
glibc 2.28 and of the unsigned macOS program holds for the core too.

Ship `ttam-core` inside your own install, at a path your app knows, and put it on no `PATH`. Ship
its `LICENSE` and `THIRD-PARTY-LICENSES.txt` with it.

## The conversation

Start `<path>/ttam-core query` with standard input and output as pipes. Standard error carries
diagnostics for a person: log it or discard it. Every line is one compact JSON object in UTF-8,
ended by `\n`.

1. **The hello.** The core writes `hello` first, before any pass. Check its `schema_version` and
   `query_version` (see [Versions](#versions)).
2. **A `get`.** Send `{"id":1,"type":"get"}` for a snapshot of the sessions and accounts, or
   `"usage":"live"` in it to let that pass ask the providers for plan usage. Each `get` is
   answered by one `snapshot` line with the same `id`, or an `error` line. How often you ask is
   your pace: between requests the core runs no pass.
3. **Matching answers.** Answers can arrive out of order, so give requests that are outstanding
   together distinct IDs. While one request is served one more may wait; a third is answered
   `busy`.
4. **Lines you do not know.** Read a line's `type` first, and skip a type you do not know. A pass
   that stands still for 5 seconds, as on a home that does not answer, writes a `waiting` line
   before its answer.
5. **The end.** Close the core's standard input, or send `{"type":"end"}`. The core exits with
   code 0 within about a quarter of a second, and a request it has not answered by then gets no
   answer. Closing only its standard output does not end a core that waits for a request.

```text
core: {"type":"hello","version":"0.1.0-alpha.1","build":"0123456789ab","schema_version":8,"query_version":2}
app:  {"id":1,"type":"get"}
core: {"id":1,"type":"snapshot","settling":true,"usage":"cached","snapshot":{"schema_version":8,…}}
app:  {"id":2,"type":"get","usage":"live"}
core: {"id":2,"type":"snapshot","settling":false,"usage":"cached","snapshot":{"schema_version":8,…}}
app:  {"type":"end"}
```

The second answer says `cached` because this core was started without `--live-usage`. The
`snapshot` object is exactly what `ttam --json` prints.

A health check starts the core with its standard input closed: it writes the one `hello` line,
runs no pass and exits with code 0.

Keep one core running for as long as your app shows its data. CPU history, events and output
deltas come from earlier passes of the same process. A snapshot marked `settling`, such as the
first of a process, may be incomplete and is worth asking again.

The [JSON reference](json-schema.md) is the contract: the
[lines and their rules](json-schema.md#lines-ttam-query-and-ttam-stream), the
[snapshot](json-schema.md#snapshot), and [identity and joins](json-schema.md#identity-and-joins)
for tying a row to a session your app started.

## The arguments

The core's settings are its arguments. They may stand before or after `query`.

| Argument | Meaning |
|---|---|
| `--home ID:LABEL=PATH` | Add a home to the ones found, for `claude`, `codex`, `antigravity` or `grok`. Repeat for more, up to 32 per provider. |
| `--binary ID=PATH` | The executable a usage query of `claude` or `codex` runs, when not the one found on `PATH`. Once per provider. |
| `--live-usage` | Let a `get` that says `"usage":"live"` ask the providers for plan usage. |
| `--keychain` | On macOS, let usage queries read the sign-ins kept in the login keychain. |
| `--no-usage ID` | Never ask this provider for plan usage. Repeat for more. |
| `--help`, `--version` | Print and exit with code 0. |

The core finds homes as `ttam` does ([provider homes](guide.md#provider-homes)): from the user's
home folder and the provider variables in the environment you start it with, such as
`CODEX_HOME`. An argument it does not understand gives one line on standard error, no `hello` and
exit code 2. The other exit codes are in the
[reference](json-schema.md#exit-codes-and-generation).

## What it reads, what it sends, what it never does

**It reads, and never writes:**

- the agents' own files: session registrations, transcripts and databases, without a lock, and T3
  Code's thread state;
- the running processes: their identity, arguments, CPU and memory, and of an agent's environment
  only the variables that name its home and TTAM's own mark on its usage queries;
- what the providers cached of plan usage: Claude Code's account file, Codex's session files, and
  the Claude status line export if one is there;
- to tell whose a cached reading is, the account and organization IDs in Claude Code's account
  file and the account ID in Codex's `auth.json`. That file also holds tokens; they are not used.

The [guide](guide.md#what-ttam-reads) says this in detail. The core reads no settings file and
never looks at `~/.ttam/config.toml`, and it writes no file.

**With no argument** it starts no provider's program, sends nothing over the network and uses no
token. A `get` that asks for live usage is answered from what the providers cached.

**With `--live-usage`** the pass of a `get` that says `"usage":"live"` asks the providers for plan
usage that is due, as [account usage](account-usage.md) says per provider:

- Where the core can read a home's saved sign-in and tie it to the home's account, it sends one
  request with that sign-in to the provider's usage endpoint at a fixed address. The token serves
  only that request: it is never refreshed, written, logged, kept or put into a line.
- Otherwise the provider's own program answers (Claude Code, or `codex app-server`), in a private
  short-lived process that never sends a prompt and ends with the core. That program does its own
  startup work in its own home: its logs, caches and sign-in, and Codex's may start the MCP
  servers configured there. A provider's program may also be started only so that it renews an
  expired sign-in.
- `--no-usage` takes a provider out of this.

**`--keychain`** matters only on macOS, where Claude Code, the Cursor CLI and Antigravity keep
their sign-ins in the login keychain. It is off unless given, because a locked keychain or an
item that asks for confirmation shows a dialog on the Mac's screen, over your app. Without it,
the Cursor and Antigravity accounts there say that their sign-in was not read, and Claude Code
answers for Claude.

**It never** ends a session or a process of an agent: it has no request that acts. It opens no
network listener, sends no telemetry and makes no model call.

**Beside the user's `ttam`.** A `ttam` the user runs and your core share nothing. Each asks a
home at most once a minute, so with both running a home can be asked twice a minute. [When TTAM
asks](account-usage.md#when-ttam-asks) has the rest of the pace.

## Versions

Below 1.0.0 any release may change the lines and the snapshot. Pin one build by its archive name
and checksum, and compare the hello's `schema_version` and `query_version` with the ones your app
reads: a different number means a shape your app does not know. From 1.0.0 on, changes within a
major version add only (fields, enum values, line types), and anything else comes with a new
major version. Ignore fields you do not know, and treat an enum value you do not know as unknown
([versioning](json-schema.md#versioning)).

## Test your side without agents

[tests/fixtures/json/](../tests/fixtures/json/) holds two recorded conversations of invented
data, `query-usage-on.jsonl` and `query-usage-off.jsonl`. Each line is one record: a line the
core writes, a line the consumer writes, the consumer closing the input, or the exit code. Replay
them against your reader and your view. [Recorded
conversations](json-schema.md#recorded-conversations) says what each record means and what the
invented machine holds. The schemas in [schemas/](../schemas/) validate every line.

## What it is not

- Not a library: the Rust crate `ttam-core` is how the app is built, is not published, and makes
  no promise to other code. The program and its lines are the interface.
- No binding for another language, and no daemon: the core lives as long as your app keeps it.
