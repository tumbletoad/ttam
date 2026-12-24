# Account usage

How TTAM learns how much of each account's plan is left: when it asks, whose reading it is, what
it reads of each provider's saved sign-in and what it sends. The [guide](guide.md) covers the rest
of TTAM; how each provider behaves, as observed, is in the [design notes](design.md).

Local caches hold only the limits a provider last fetched for itself, so without asking, the
figures can be hours old. TTAM therefore asks each provider for each home's plan usage, at the
least cost that stays true, and never with a prompt or a model turn.

| Provider | How TTAM asks | Endpoint |
|---|---|---|
| Codex | `codex app-server` in a private process | none of TTAM's own |
| Claude | Claude's usage service with the saved sign-in, else Claude Code in a private process | `GET https://api.anthropic.com/api/oauth/profile` and `GET https://api.anthropic.com/api/oauth/usage?cedar_ember=1` |
| Antigravity | Google's quota summary with the saved sign-in | `POST https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary`, or `cloudcode-pa.googleapis.com` for a business sign-in |
| Cursor | Cursor's usage service with the CLI's saved sign-in | `POST https://api2.cursor.sh/aiserver.v1.DashboardService/GetCurrentPeriodUsage` |
| Grok | xAI's billing service with the saved sign-in | `GET https://cli-chat-proxy.grok.com/v1/billing?format=credits` |

None of these endpoints is a documented public API. Each is what the provider's own clients ask,
so a provider can change or refuse it at any time; the account then keeps its last reading and
says why once that is no longer live, never a guessed figure.

## The order of routes

TTAM reads an account's plan usage by four kinds of route, and asks by them in this order. What a
row shows is the newest reading, whichever route gave it. Routes 2 and 3 can each be turned off
([Turning it off](#when-ttam-asks)).

1. **A fresh reading the agent app saved itself.** It costs nothing. Claude: while Claude Code's
   [saved answer](#claude) or TTAM's own reading is under five minutes old, the scheduled query
   waits; a check of the resets that is due, as the first one is, and `u` still ask. Codex: while
   the session rollouts hold a reading of every limit TTAM's last answer listed, each newer than
   that answer, the scheduled query waits until the oldest of them is a minute old; `u` still
   asks.
2. **TTAM's own web request** with the home's saved sign-in, from TTAM's own process: one or two
   HTTPS requests. A small program can run beside it: Apple's `security` tool to read a macOS
   keychain item, and on Windows `agy models` to renew an expired Antigravity sign-in.
3. **The provider's own program** in a private, short-lived process that is sent no prompt: the
   CPU and memory of a program's start, and its own startup work.
4. **The newest saved reading.** The row shows the newer of TTAM's own reading and one the agent
   app saved, such as a Codex rollout written after the app-server answered, and one five minutes
   old or more with its age.

No route costs a model turn, and three programs are not asked. `agy -p=/usage` answers without a
turn today, but `agy` sends a slash command it does not know to the model, so a version that
drops or renames it would cost a turn. `grok usage --json` refused on the install observed, without
a request: its help says the plan's usage needs Grok's background service. The Cursor CLI prints no
usage. The design notes have what was observed for
[Antigravity](design.md#antigravity-plan-usage) and [Grok](design.md#grok-plan-usage). Each table
below names a provider's routes in the order TTAM tries them, the sign-in each reads on Windows,
Linux and macOS, and when TTAM goes on to the next.

**Claude**

| Route | Sign-in | Goes on when |
|---|---|---|
| 1. Claude Code's saved answer in the account file | none | neither it nor TTAM's own reading is under five minutes old, a reset check is due, or `u` asks |
| 2. The profile and usage requests | Windows and Linux: the home's `.credentials.json`; macOS: its [keychain item](#the-macos-keychain) | TTAM may not use the sign-in, as where Claude Code keeps it in Windows Credential Manager, or three requests in a row cannot reach the service, one in a one-shot pass ([When Claude Code answers](#claude)); a keychain item the keychain withholds goes to 4 |
| 3. Claude Code in a private process | Claude Code's own | its query fails: the next waits five minutes |
| 4. The newer of Claude Code's saved answer, the [status line export](#claude-codes-status-line-export) and TTAM's own last reading | none | no next route |

A token that expires within a minute, or that the service rejects with a 401, is no reason to go
on: TTAM starts Claude Code once to renew it and drops its answer. If the token changed, the web
request follows at once; if not, the renewal wait applies ([An expired sign-in](#claude)).

**Codex**

| Route | Sign-in | Goes on when |
|---|---|---|
| 1. The [session rollouts](#cached-readings), when newer than TTAM's last answer | none | the last query did not answer with a reading, a limit it listed has no newer report, the oldest of those reports is a minute old, a window they report has reset, or `u` asks |
| 3. `codex app-server` in a private process | Codex's own; TTAM reads only the account ID in the home's `auth.json`, on every system | its query fails: the next waits twice as long, up to five minutes |
| 4. The [session rollouts](#cached-readings) | none | no next route |

A rollout names no account, so it delays a query only where TTAM can name the home's account,
after an answer for the sign-in seen, and while nothing questions that answer. The row shows the newer of the two readings.

**Antigravity**

| Route | Sign-in | Goes on when |
|---|---|---|
| 2. Google's quota summary | Windows: the home's `antigravity-oauth-token`, else for the default home Credential Manager; Linux: the token file, not the Secret Service; macOS: the token file, else for the default home the keychain item ([What is read](#antigravity)) | no next route: only this request gives usage. On Windows an expired sign-in in the default home's Credential Manager entry starts `agy models`, at most once an hour, to renew it before TTAM asks again ([An expired sign-in](#antigravity)) |

**Cursor**

| Route | Sign-in | Goes on when |
|---|---|---|
| 2. Cursor's usage service | where the CLI keeps it ([What is read](#cursor)). Windows: `auth.json` in `%APPDATA%\Cursor`, then `auth.dpapi` where DPAPI is the store; Linux: `auth.json` in `~/.config/cursor`, not the Secret Service; macOS: the keychain item, or with `AGENT_CLI_CREDENTIAL_STORE=file` `auth.json` in `~/.config/cursor` | no next route. An expired sign-in shows `⊘ expired`: TTAM asks nothing and starts no CLI to renew it |

**Grok**

| Route | Sign-in | Goes on when |
|---|---|---|
| 2. xAI's billing service | the home's `auth.json`, on every system | no next route. An expired sign-in shows `⊘ expired`: TTAM asks nothing and starts no CLI to renew it ([Grok](#grok)) |

Antigravity, Cursor and Grok have only the web request and save no reading TTAM reads. After a
failed request the account keeps TTAM's own last reading of this run
([Whose reading it is](#whose-reading-it-is)).

## When TTAM asks

- **The live view and the browser view** ask a home every minute while a session works in it or did
  in the last two minutes, and every five minutes otherwise: nothing in such a home spends the
  account, so its figures change only with a window's reset or the account's use elsewhere. A
  session without a known state, such as a Cursor chat in a turn, counts as working; a helper does
  not. A home that starts working is asked once its last query is a minute old. A Claude home is
  asked every five minutes either way, since Claude's service allows less than one request a minute
  per account, whoever asks. A home is asked at once when its sign-in changes (another account, or
  none), and in the terminal on `u`. A fresh reading the agent app saved puts the next query off
  ([the order of routes](#the-order-of-routes)).
- **The live view asks nothing while it shows no usage**: no PLAN, no group line with usage and
  no `U`, as on the settings page, under help or in a window below the minimum size. A query
  already running still delivers, `u` asks as before, and a home that became due meanwhile is
  due as soon as usage shows again.
- **`ttam usage`** asks by default. Other one-shot modes (`--once`, `--json`, `doctor`, `explain`,
  redirected output) ask only with `--live-usage` or `[usage] live = true`, and then wait up to
  about 25 seconds.
- **`ttam query`** asks only in a pass whose request permits it, and never waits; **`ttam stream`**
  asks only when told to, as the one-shot modes do. **`ttam-core query`** asks as `ttam query`
  does, and only when started with `--live-usage` ([TTAM Core](embedding.md#the-arguments)).
- In the live view and the browser view, queries that start a provider's program, Claude Code's or
  Codex's, run one at a time, so a home can wait its turn; a one-shot pass starts them all at once,
  and no Claude Code once it would have under 10 seconds left to answer, except where TTAM reads no
  Claude sign-in (`requests = false`). A row shows `◌` while its own query runs.
- An account with no plan usage, such as an API key sign-in or a signed-out home, shows
  `⊘ no plan usage` and is asked again every 30 minutes.
- A home whose folder is missing is not asked until it appears.

**Failures and refusals.** After a failed query the wait doubles, up to five minutes, so a Claude
home stays at five; `u` retries at once. A service can turn a request away: a 429, a 503 with a
positive `Retry-After`, and for Claude also a 403 or a rate-limit error in a successful answer.
TTAM then waits what the service asked, else five minutes, doubled with each refusal in a row, at
most an hour, plus up to a fifth at random. That wait holds also for `u`. It lives in the running
TTAM's memory, so a new one-shot run knows nothing of an earlier run's refusal. A refusal never
starts a provider's program. A failure starts one only for Claude: Claude Code reads a home whose
service could not be reached three times in a row, and renews a token the service rejected
([Claude](#claude)).

**Turning it off.** `--no-live-usage` or `[usage] live = false` turns off every query: TTAM then
starts no helper and makes no request. `usage = false` in a provider's table turns off that
provider's, and `--live-usage` does not override it. Two switches turn off one kind of route for
every provider: `--no-usage-requests` or `[usage] requests = false` makes no request of TTAM's own
with a saved sign-in, and `--no-usage-programs` or `[usage] programs = false` starts no provider
program, to ask usage or to renew a sign-in (Claude Code, `codex app-server`, and on Windows
`agy models`). Only Claude is asked both ways, and `requests` or `programs` in `[claude]` turns
either off for Claude alone. Every other provider is asked one way, so with that way off it is not
asked, as with `usage = false`; its table refuses the two keys and says so. With programs off, no
provider program is started and no sign-in renewed, and requests go on with the saved sign-in, so an
expired Antigravity sign-in shows `⊘ expired`. With requests off, TTAM uses no token for a request
of its own, and for Claude reads none. With every query off, with `usage = false`, and for a
provider with no kind of route left on, TTAM still reads, to tell whose a cached reading is, the
account ID in a Codex home's `auth.json` and the account and organization IDs in Claude Code's
account file, never a token. The flags win over `[usage] live`. Antigravity, Cursor and Grok keep no
cache TTAM reads, so with their queries off their accounts are not listed.

## Whose reading it is

- A reading of any source is live while it is under five minutes old: TTAM's own query, Claude
  Code's saved answer, the Claude status line export or a Codex rollout. Older, it is a cached
  reading with its age. Which readings also hold back the next query is in
  [the order of routes](#the-order-of-routes). A query of Claude Code is dated when TTAM asked,
  but Claude Code may answer from its own saved reading: under a minute old, or up to an hour old
  after its fetch failed.
- A reading belongs to the account signed in when it was taken. When another account signs in to
  a home, its earlier readings are dropped, an answer on its way is discarded and the home is asked
  again.
- A query that failed, timed out or was refused, or a sign-in removed or locked meanwhile, says
  nothing of whose the reading is: the row stays live, and says why once the reading is older.
- A sign-in that has expired or names no account shows at once, and TTAM's own reading beside it
  is no longer live.
- Evidence that a reading may be another account's ends its liveness at once: another sign-in than
  the one checked, a credential or answer of another account or organization, a signed-out answer
  for a sign-in that names an account, or a 401 from Antigravity, Cursor or Grok. This lasts until
  the provider answers for the sign-in seen, the sign-in changes or the home goes.
- While a saved sign-in cannot be read for a moment, as while it is being written, the entry keeps
  what it showed, says the account is unknown, and nothing is asked.

## Requests TTAM makes itself

For Claude, Antigravity, Cursor and Grok:

- **Only the fixed address.** No other host, no proxy from the environment and no redirect. The
  user agent names TTAM. A request ends within 15 seconds (5 for each Claude request). When TTAM
  quits it stops waiting at once, and a write already under way may finish. Reading the saved
  sign-in, before the request and after it, is outside that limit.
- **The token serves only that request.** It is never refreshed, written, logged, stored, shown or
  put into JSON output, and nothing is written to the sign-in, the home or any provider file.
- **Only what tells the account.** Of the sign-in TTAM reads the access token, its expiry and what
  names the account, which it hashes at once and never keeps. A check at every collection pass
  notices another account signing in by the file's size, write time, identity and change time.
  Each query reads the sign-in again before it asks and once the answer comes, and takes the
  answer only when both name the account the check saw.
- **In memory.** TTAM clears its own copies of the token. The copy the HTTP and TLS libraries make
  to send it is freed, not cleared, when the request ends. A token saved with a JSON escape, which
  the CLIs do not write, passes through the parser's buffer without being cleared, and is not used.

## The macOS keychain

On macOS Claude Code, the Cursor CLI and Antigravity's default home keep their sign-ins in the login
keychain. TTAM reads them by default, through the same Apple tool the apps use.
`[usage] keychain = false` turns that off, and `--no-keychain` for one run; `--keychain` turns it on
for one run over the file. Off, the Cursor and Antigravity accounts kept there show
`⊘ sign-in not read` and say that reading is turned off. For a Claude home TTAM can still ask Claude
Code, unless its programs are off or the home was
[found from a running agent](#a-home-found-from-a-running-agent).

| Provider | Service | Account | What it holds |
|---|---|---|---|
| Claude Code | `Claude Code-credentials`, or for a home that `CLAUDE_CONFIG_DIR` names `Claude Code-credentials-` and the first 8 hex digits of the SHA-256 of that path | the user name (`USER`), or `claude-code-user` when it holds other characters | the JSON of `.credentials.json` |
| Cursor CLI | `cursor-access-token` | `cursor-user` | the access token |
| Antigravity, the default home without its token file | `gemini` | `antigravity` | the saved sign-in |

- **How it is read.** A usage query runs Apple's `/usr/bin/security find-generic-password` by its
  absolute path, with the service, the account and the login keychain as its arguments and none of
  TTAM's variables, in a private process that ends after 3 seconds, since TTAM does not wait for
  an answer at a dialog. The answer is taken only
  when the tool names the login keychain as where it found the item: it searches the user's other
  keychains when it cannot open the one it is given. The secret is read into a buffer that is
  zeroed after, and only what the sections below name is taken of it. The checks
  at each collection pass start no process: they use the account the latest query found.
- **macOS may ask.** Each app lets Apple's tool read its own item, so normally nothing shows. At the
  Mac's screen, a locked keychain or an item that asks for confirmation can show a dialog, and
  ending the tool at its time limit does not take it back. In an SSH session without access to the
  screen a locked keychain cannot ask: the read fails and nothing appears. One already unlocked
  answers there too, for an item that lets the tool read it without confirmation.
- **An item the keychain withholds.** A read that is refused, runs out of time or gives no clear
  answer, or a login keychain file that is not there. The account shows `⊘ sign-in not read` and
  says why, and the item is not read again until TTAM starts again. A Claude home then keeps its
  cached reading and TTAM starts no Claude Code for it, also once its account file names no account,
  since Claude Code would read the same item and macOS could ask again.
- **An item the tool does not find.** It is looked for again at the usual pace, so a sign-in made
  meanwhile appears; so is an item whose content TTAM cannot make out, and one whose read TTAM
  cancelled. The tool says "not found" also for some errors of its search, so TTAM says that it
  found no sign-in, never that none is saved. Cursor and Antigravity accounts then show
  `⊘ sign-in not read`, as does a Cursor CLI signed in with an API key ([Cursor](#cursor)). For a
  Claude home TTAM can ask Claude Code, as with reading off.
- **A Claude sign-in TTAM does not get at.** The item of a home that `CLAUDE_CONFIG_DIR` names has a
  name made from that path. TTAM does not find it where Claude Code was given the path under another
  spelling, and looks for none where the path is not ASCII, or without a user name. Of a sign-in so
  large that Claude Code splits it over more items, TTAM reads the main one alone. Where that leaves
  TTAM without a sign-in, it can ask Claude Code. Under another spelling Claude Code finds none
  either, since TTAM gives it the path it knows.
- **Who the sign-in is for.** As on the other systems: Claude's against the account file and its
  profile, Cursor's and Antigravity's by the account the first read names, which every later read
  must name too. An item has no stamp to tell that it changed, so Claude Code's answer for a home
  whose item is in the keychain is taken only where a read of the item once it answered finds the
  token and account read before it started; a read the keychain does not give takes nothing.

## A home found from a running agent

A home TTAM knows only because a running agent's environment names it may be another program's
scratch folder, so TTAM starts no provider program in it: no `codex app-server`, and no Claude Code
to ask usage or to renew a sign-in. Where that leaves a home unasked, its row shows its saved reading
with its age, and once none is live a note says how to add the home, after which it is asked as any
other.

- A Codex home found so is not asked.
- A Claude home found so is asked with its saved sign-in, so with `requests = false` it is not
  asked. Without a sign-in TTAM may use, it is not asked and the note says so. One that has expired
  or that the service rejects shows `expired` until the agent using the home renews it. A service
  that cannot be reached is asked again, never read through Claude Code.
- Antigravity, Cursor and Grok start no program in such a home anyway.

## Codex

Each Codex home, except [one found only from a running agent](#a-home-found-from-a-running-agent),
gets a `codex app-server` that is asked only for initialization, `account/read`
with `refreshToken:false` and `account/rateLimits/read`. TTAM reads no token and asks for no
forced refresh; to tell which account is signed in it reads only the account ID in the home's
`auth.json`. The query permits Codex's normal startup in that home: logs, caches, its own
authentication work, and possibly configured app-scoped MCP servers. A home whose sign-in names no
account is asked all the same, and the answer says whether one is signed in.

A query of Codex, or of Claude Code, runs the provider's executable in a private, short-lived
process. It has 20 seconds to answer, 10 for a start of Claude Code that only renews a sign-in.
TTAM ends the process with everything it started once it has answered or its time is up; after a
reading, Claude Code first gets up to three seconds to exit by itself. TTAM lists it, and those of
another TTAM, under HELPERS as a `TTAM usage query`, never as a session. No running agent is
contacted.
`--binary ID=PATH` or `binary` in the provider's table picks the executable when it is not on PATH;
Claude Code is also looked for in `~/.local/bin`. TTAM never runs an npm shell wrapper.

## Claude

Claude's usage service answers an account's plan usage and its usage resets at once. TTAM asks it
with the home's saved sign-in, and starts Claude Code instead only where it may not use that
sign-in or cannot reach the service. One attempt never asks both ways. TTAM shows resets and never
redeems one.

- **What is read.** The home's account file `.claude.json` (beside the default home, inside any
  other): its account, its organization and whether Claude Code keeps the sign-in in Windows
  Credential Manager. The home's `.credentials.json`, or on macOS its
  [keychain item](#the-macos-keychain): the access token, its expiry, its scopes and the account
  and organization. The whole credentials file, which also holds the refresh token and
  MCP servers' sign-ins, is read into a buffer that is zeroed after.
- **Whose usage it is.** The profile endpoint says whose a token is, once per token. The usage is
  asked only with a token the profile confirmed as the account and organization the account file
  names, and an answer is taken only when it says it is for that organization. Of the profile only
  the two IDs are read. A token of another account asks nothing and starts no Claude Code.
- **What is shown.** The usage windows, limits, extra usage and the number of usage resets the
  account can use, with when the first expires. An answer that does not state each reset in full
  gives no count. The plan is named from the account file, such as `Claude Max 20x`. A sign-in
  without the `user:inference` and `user:profile` scopes shows `⊘ no plan usage`.
- **A conflicting plan.** If Claude Code's account file reports no billing and gives no valid
  plan name, TTAM leaves a Pro or Max tier unconfirmed. It shows no plan name and ignores usage
  and reset counts older than the profile, when the profile has a valid timestamp. A later
  reading can still show. A refused request alone says nothing about a subscription ending.
- **Claude Code's saved answer.** Claude Code saves each usage answer it fetches in the account
  file, without the resets. The row shows the newer of that answer and TTAM's own. While a reading
  under five minutes old is shown the scheduled query waits. `u` still asks, and so does a check
  of the resets, once at start and then every ten minutes (30 for an account outside the resets
  programme), which asks the service for the usage along with them.
- **An expired sign-in.** A token that has expired, expires within a minute, or that the service
  rejects, asks nothing. TTAM starts Claude Code once, which renews it as it asks its own usage,
  and does not use that answer. If the token was not renewed, TTAM waits 30 minutes, then an hour,
  up to four hours, or until the credentials file changes. A keychain item has no stamp to tell
  that it changed, so on macOS with the keychain only the time ends that wait. With
  `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` set, Claude Code fetches nothing and renews nothing,
  and the row says so.
- **When Claude Code answers.** Where no sign-in is saved or it cannot be parsed, where the
  account file names no account and organization, where Claude Code may sign in with something
  else (see *Not read* below), and after three attempts in a row that could not reach the service
  (one in a one-shot pass), since Claude Code may use a proxy TTAM does not. The service is tried
  again every 30 minutes.
- **How Claude Code is asked.** In stream-json mode with hooks, MCP servers, tools, settings files,
  session persistence and the auto-updater disabled, and only with the `initialize` and
  `get_usage` control requests, never a user message. It may do its own authentication work and
  write its state and account files, including its usage cache. Its answer is taken only when the
  credentials file did not change while it ran. It holds no resets: TTAM reads those alone every
  ten minutes where the credentials name the account file's account and organization.
- **Not read.** TTAM does not work out which sign-in Claude Code would use. It reads no sign-in when
  a variable in its environment hands Claude Code a token, key or account, another provider or
  address, a profile, its plain mode, another place for its sign-in or a host that manages it (the
  [design notes](design.md#other-ways-claude-code-signs-in) list the families); when the home
  holds a legacy `.config.json`; on Windows when Claude Code keeps its sign-in in Credential
  Manager; on Linux when its remote sign-in files are there; and on macOS without the
  [keychain](#the-macos-keychain).
- **A home whose settings replace its sign-in.** The home's own `settings.json` can hand every
  session in it a gateway address, a token, an API key, another provider (in its `env`) or an
  `apiKeyHelper`. TTAM looks whether it does, with the same list of variables, and keeps only which
  one it found, never a value. Such a home shows `⊘ account not shown` with the setting's name: no
  plan, no figures and no shared account, and TTAM reads no sign-in there, asks nothing and starts
  no Claude Code, also on `u`. Without the setting the home is asked afresh. A `settings.json` that
  cannot be read or parsed leaves the account unknown, and the row says so. Known limits:
  - Managed policy, a project's settings, `--settings` and a session's own environment are not read.
  - An address alone counts too, also where a gateway passes the saved login through.
  - A folder with a `settings.json` and no `.claude.json` is not found as a home by itself; add it
    to [`homes`](guide.md#provider-homes).
  - A query already running when the settings change may still read the sign-in or send its
    request; its answer is dropped.
- **Switching it off.** `requests = false` in `[claude]` or `[usage]` reads no Claude sign-in and
  makes no request: no token is read, and Claude Code answers for the homes it may be started in,
  without resets. A [found home](#a-home-found-from-a-running-agent) then has only its saved
  reading, with the words on adding it unless Claude's programs are off too. The account and
  organization IDs in Claude Code's account file are still read, to tell whose a reading is.
  `programs = false` starts no Claude Code: the usage service alone answers, a home whose sign-in
  TTAM may not use is not asked and its row says so, and an expired sign-in shows `⊘ expired` until
  the Claude Code that uses the home renews it. `usage = false` asks nothing and reads no token: the
  saved readings stay.

## Antigravity

TTAM asks Google's quota summary with the home's saved sign-in.

- **What is read.** The home's `antigravity-oauth-token` file, or for the default home without it
  the Windows Credential Manager entry `gemini:antigravity` or the
  [macOS keychain item](#the-macos-keychain). Of it: the access token, its expiry,
  the sign-in method and the account's email, which is hashed at once.
- **What is asked.** One `POST` with the body `{}`, to the host the opening table names for the
  sign-in's kind, and never to the other, also when the first fails. The user agent is
  `ttam/<version> antigravity/hub/2.24.0`, since Google refuses one without `antigravity` and gives
  the Gemini model groups only to that product token.
- **What is shown.** A line per window of each model family, such as `Gemini Models 5h` and
  `Gemini Models week`. Google names no plan.
- **An expired sign-in.** The token lives an hour, and only a launch of Antigravity renews it. On
  Windows, when the default home's sign-in in Credential Manager has expired, TTAM runs
  `agy models` from PATH at most once an hour: in the temporary folder, with its input closed and
  output discarded, without the variables that point `agy` elsewhere, for at most 20 seconds. Any
  other home, a token file, the macOS keychain and Linux are not renewed: the row says
  `sign-in expired: start Antigravity`.
- **Not supported yet.** The Secret Service keyring on Linux: the account shows
  `⊘ sign-in not read`.
- **Known limit.** A home is taken as the default home when it is first listed. If the default
  home is a link that is then moved to another profile while the first stays listed, the first
  keeps reading the shared Credential Manager entry or keychain item, which is then the other
  profile's, until TTAM starts again. A sign-in that names no account is never used; the account shows
  `⊘ no account`.

## Cursor

TTAM asks Cursor's usage service with the sign-in the CLI saved for the user.

- **What is read.** The CLI's sign-in, in the CLI's own order: `auth.json` in `%APPDATA%\Cursor`
  on Windows or `~/.config/cursor` on Linux, else on Windows `auth.dpapi` beside it, which Windows
  decrypts for the current user, and on macOS the
  [keychain item](#the-macos-keychain) alone. Of it only the access token's expiry and subject, which names the
  account. The refresh token, an API key or Bedrock keys are only seen to be there. The IDE's own
  sign-in is not read.
- **What is shown.** The plan's share used in the current billing cycle, and a line each for
  `Auto and Composer` and `Other models`, each a share of its own allowance. The plan's name has a
  request of its own, which is not made, so PLAN shows `—`.
- **An expired sign-in.** The token lives about two months, and the CLI renews it when it runs.
  TTAM asks nothing meanwhile; the account shows `⊘ expired`.
- **Not supported yet.** A credential in the Linux Secret Service or the Windows Credential
  Manager (`CURSOR_CLI_WINDOWS_CREDENTIAL_MANAGER=1`): TTAM still uses one in `auth.json` first, as
  the CLI does, but cannot read those stores, so on Linux it reads only `auth.json`. A sign-in kept
  in memory (`AGENT_CLI_CREDENTIAL_STORE=memory`) and one that `APPDATA` or `XDG_CONFIG_HOME`
  moves: there no sign-in is read. TTAM reads these variables in its own environment, and the
  account shows `⊘ sign-in not read`. On macOS the CLI keeps its sign-in in the keychain unless
  `AGENT_CLI_CREDENTIAL_STORE=file`; an API key there is not read, and the account shows that no
  sign-in was found in the keychain.

## Grok

TTAM asks xAI's billing service with the home's saved sign-in.

- **What is read.** The home's `auth.json`, only the CLI's own login at xAI: the access token with
  its user and expiry, the saved expiry, the sign-in mode, and the user, team and principal it is
  for. The refresh token, the email and everything else are skipped, and the CLI's logs and
  sessions are never read.
- **What is shown.** The share of the plan used in its current period, named by its length, with
  the period's end as its reset. A free account has one weekly period. The answer names no plan,
  and its prepaid balance names no unit, so neither is shown.
- **An expired sign-in.** The CLI renews its token while it runs. With an expired token TTAM asks
  nothing, and an earlier reading shows as `⊘ expired · cached 40m`.
- **Not supported yet.** A sign-in the CLI takes from elsewhere than the home's
  xAI login: one given in a variable or another file, an external program, another issuer or
  client, a forced team or principal, a Cursor login or key, or a second login in `auth.json`. TTAM
  reads the variables (`GROK_AUTH*`, `GROK_OIDC_*`, `GROK_OAUTH2_*`, `GROK_FORCE_LOGIN_*`,
  `CURSOR_API_KEY`) in its own environment and searches the CLI's configuration files for such
  settings, even in a comment; where one applies, no sign-in is read and the account says why.

## Cached readings

Without a live query, Claude limits come from Claude Code's own usage cache in each home's account
file, Codex limits from its session rollouts, and Claude limits and context windows also from the
status line export below. Neither the export nor a Codex rollout names its account: after an
account switch TTAM saw, records written before it are not used, also the new account's, until the
next record. A one-shot run cannot tell.

## Claude Code's status line export

A Claude Code status line command can also write a small record per session, which TTAM reads for
the account's limits and the session's context window. TTAM never installs such a command or
changes Claude settings. Only a Claude Code CLI that runs its status line writes records: SDK and
hosted sessions never do.

The folder is `$XDG_CACHE_HOME/ttam/claude-statusline`, or `~/.cache/ttam/claude-statusline`. Its
records name no account or home, so only the default Claude home uses them. Each file is
`<session_id>.json` and holds only these fields:

```json
{
  "session_id": "11111111-2222-4333-8444-555555555555",
  "written_at": 1794390000000,
  "context_window_size": 1000000,
  "rate_limits": {
    "five_hour": { "used_percentage": 25, "resets_at": 1794400000 },
    "seven_day": { "used_percentage": 60, "resets_at": 1794690000 }
  }
}
```

- `written_at` is Unix milliseconds; a reset is Unix seconds or a timestamp string. A missing
  window or capacity is `null`, never zero.
- Write nothing else: no prompt, message, tool argument, key or email.
- Write after the status line's normal output. Create the folder with mode `0700`, write a
  temporary file with mode `0600` and rename it over the session's file. Catch errors so that
  they never break the status line. A session ID is 1 to 128 letters, digits, `_` or `-`.
- TTAM reads ordinary files up to 64 KiB and ignores records older than 24 hours. A context window
  is matched to the exact session ID.

## `ttam usage`

`ttam usage` prints a block per account and exits: the lines that `U` shows in the live view, with
local times. A line breaks between two facts to keep within 80 columns, and a single long one, such
as a note, a reason, a source or a heading of many homes, stays whole. `ttam usage` collects no
sessions, though it reads Codex's cached limits from its session files. Coverage warnings go to
standard error. `--once` sums each account up in a line, or more where 80 columns are too few: its
state, and the share used of each limit with the time to its reset.

```text
$ ttam usage
Claude Code  Max 20x
status    ● live
5h        6.0% used, 51% of the time passed · resets in 2h26 (Nov 18 02:30)
week      36.0% used, 61% of the time passed · resets in 2d18h (Nov 20 18:04)
read      2s ago (Nov 18 00:04)
source    live Claude usage service

codex-work + codex-personal  Plus
status    ● live · ✗ weekly limit
5h        no reading
week      100.0% used, 20% of the time passed · resets in 5d15h (Nov 23 15:04)
            limited: weekly limit
read      1s ago (Nov 18 00:04)
source    live Codex app-server account query
homes     codex-work · ○ cached · read 3h00 ago (Nov 17 21:04)
            cached Codex rollout rate_limits
          codex-personal · ● live · read 1s ago (Nov 18 00:04)
            live Codex app-server account query
```

It asks live by default and can take up to about 25 seconds. `--cached` asks nothing and reports
what the providers cached, which leaves out Antigravity, Cursor and Grok. `--json` prints a
[usage report](json-schema.md#usage-report). `ttam --demo usage` prints synthetic accounts.

| Exit code | Meaning |
|---|---|
| 0 | every listed home has a reading, or an answer that its account has no plan usage (an Antigravity, Cursor or Grok sign-in that is expired or kept where TTAM does not read it counts) |
| 3 | a home has neither, or no home is listed |
| 4 | it gave up on a read that did not answer |
| 1 | an error, such as an invalid configuration |

A reading can still be cached and old after a failed live query: check `status.live` and
`observed_at_ms` in the JSON.
