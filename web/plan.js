// The PLAN pane as the terminal writes it (crates/ttam/src/ui/blocks.rs): a block per
// account with its head, a line per limit, the account's own reached limit,
// its extras and a reason. The lines are as the terminal writes them before
// it fits them to a block; app.css lays the blocks out in columns.
import { age, blank, clean, fixed, groupedDigits, seg, tokens, trim, truncate, wholePercent } from "./cells.js";
import { byCodePoint, homeName, meter, providerOf, severity } from "./agents.js";
import { addTokens, countedIn, together } from "./timeline.js";

/** @typedef {import("./cells.js").Seg} Seg */
/** @typedef {import("./wire.js").AccountUsage} AccountUsage */
/** @typedef {import("./wire.js").UsageWindow} UsageWindow */
/** @typedef {import("./wire.js").ProviderInfo} ProviderInfo */
/** @typedef {import("./wire.js").Snapshot} Snapshot */
/** @typedef {import("./wire.js").Home} Home */
/** @typedef {import("./agents.js").Table} Table */
/** @typedef {import("./timeline.js").Output} Output */
/** @typedef {import("./wire.js").EndedSession} EndedSession */

/** How a usage column tells windows apart. @typedef {{ kind: string, label: string | null, minutes: number | null }} Period */

/** The kinds in the terminal's order. A kind this page does not know reads as other: a length or a name the provider gives. */
const KINDS = ["session", "weekly", "monthly", "other"];
/** @param {string} kind */
const kindOf = (kind) => (KINDS.includes(kind) ? kind : "other");

/** @type {Period} */
const SESSION = { kind: "session", label: null, minutes: null };
/** @type {Period} */
const WEEK = { kind: "weekly", label: null, minutes: null };

/** @param {UsageWindow} window @returns {Period} */
function periodOf(window) {
  const kind = kindOf(window.kind);
  const other = kind === "other";
  return { kind, label: other ? window.label : null, minutes: other ? window.window_minutes : null };
}

/** `null` before any value, as Rust orders an `Option`. @template T @param {T | null} a @param {T | null} b @param {(a: T, b: T) => number} by */
const optional = (a, b, by) => (a === null ? (b === null ? 0 : -1) : b === null ? 1 : by(a, b));

/** @param {Period} a @param {Period} b */
function comparePeriods(a, b) {
  return KINDS.indexOf(a.kind) - KINDS.indexOf(b.kind) || optional(a.label, b.label, byCodePoint) || optional(a.minutes, b.minutes, (x, y) => x - y);
}
/** @param {Period} a @param {Period} b */
const samePeriod = (a, b) => comparePeriods(a, b) === 0;

/** `5h`, `2d`, `1w`. @param {number} minutes */
function windowLabel(minutes) {
  if (minutes === 0) return "";
  if (minutes % 10_080 === 0) return `${minutes / 10_080}w`;
  if (minutes % 1440 === 0) return `${minutes / 1440}d`;
  if (minutes % 60 === 0) return `${minutes / 60}h`;
  return `${minutes}m`;
}

/** @param {Period} period */
function periodName(period) {
  if (period.kind === "session") return "5h";
  if (period.kind === "weekly") return "week";
  if (period.kind === "monthly") return "month";
  const label = period.label === null ? "" : clean(trim(period.label));
  if (label !== "") return label;
  return period.minutes !== null && period.minutes > 0 ? windowLabel(period.minutes) : "other";
}

/** The name, with the length when another of `peers` has the same name. @param {Period} period @param {readonly Period[]} peers */
function nameAmong(period, peers) {
  const name = periodName(period);
  const length = period.minutes !== null && period.minutes > 0 ? windowLabel(period.minutes) : null;
  if (length !== null && length !== name && peers.some((p) => !samePeriod(p, period) && periodName(p) === name)) return `${name} ${length}`;
  return name;
}

/** A session or weekly window's length when it is not the usual one. @param {UsageWindow} window */
function oddLength(window) {
  const kind = periodOf(window).kind;
  const usual = kind === "session" ? 300 : kind === "weekly" ? 10_080 : null;
  const minutes = window.window_minutes;
  return usual === null || minutes === null || minutes === 0 || minutes === usual ? null : windowLabel(minutes);
}

/** @param {string} text */
const asciiLower = (text) => text.replace(/[A-Z]/g, (c) => c.toLowerCase());
/** Scopes compare trimmed and without ASCII case. @param {string | null} a @param {string | null} b */
const sameScope = (a, b) => (a === null || b === null ? a === null && b === null : asciiLower(trim(a)) === asciiLower(trim(b)));
/** @param {UsageWindow} window */
const scopeOf = (window) => (window.scope === null ? null : clean(trim(window.scope)));

/** @param {AccountUsage} account @param {string | null} scope */
const windowsOf = (account, scope) => account.windows.filter((window) => sameScope(scopeOf(window), scope));
/** @param {AccountUsage} account @param {string | null} scope @param {Period} period */
const windowFor = (account, scope, period) => windowsOf(account, scope).find((window) => samePeriod(periodOf(window), period)) ?? null;

/** @param {AccountUsage} account */
function scopes(account) {
  /** @type {string[]} */
  const found = [];
  for (const window of account.windows) {
    const scope = scopeOf(window);
    if (scope !== null && !found.some((s) => sameScope(s, scope))) found.push(scope);
  }
  return found;
}

/** @param {AccountUsage} account @param {UsageWindow} window */
function periodText(account, window) {
  return oddLength(window) ?? nameAmong(periodOf(window), windowsOf(account, window.scope).map(periodOf));
}

/**
 * A scope's first word, or else its last, or else all of it: the first that no
 * other scope of the account is called and none before it has
 * (crates/ttam/src/ui/plan.rs, scope_word).
 * @param {AccountUsage} account @param {string} scope
 */
function scopeWord(account, scope) {
  const all = scopes(account);
  /** @type {string[]} */
  const had = [];
  for (const own of all) {
    const words = own.split(/\s+/).filter((w) => w !== "");
    const others = [...all.filter((other) => other !== own), ...had];
    const word = [...words.slice(0, 1), ...words.slice(-1)].find((w) => !others.some((other) => sameScope(other, w))) ?? own;
    if (sameScope(own, scope)) return word;
    had.push(word);
  }
  return scope;
}

/** A limit's label: its period, and for a scoped limit a word of the scope after it. @param {AccountUsage} account @param {UsageWindow} window */
function limitLabel(account, window) {
  const scope = scopeOf(window);
  const period = periodText(account, window);
  return scope === null ? period : `${period} · ${scopeWord(account, scope)}`;
}

/**
 * The providers whose accounts have a five-hour and a weekly limit, which
 * show as unknown while one is missing. The "every provider" case of
 * cells.json fails when a provider's rule here and in crates/ttam/src/ui/plan.rs differ.
 */
const ACCOUNT_WIDE = new Set(["claude", "codex"]);

/** The account-wide periods an account shows. @param {AccountUsage} account */
function ownPeriods(account) {
  const own = windowsOf(account, null).map(periodOf);
  const usual = ACCOUNT_WIDE.has(account.provider) && (account.windows.length === 0 || own.some((p) => p.kind === "session" || p.kind === "weekly"));
  const periods = usual ? [SESSION, WEEK] : [];
  for (const period of own) if (!periods.some((p) => samePeriod(p, period))) periods.push(period);
  return periods.sort(comparePeriods);
}

/**
 * @typedef {{ kind: "missing" } | { kind: "invalid" } | { kind: "reset" } | { kind: "used", percent: number, resetIn: number | null }} WindowState
 */

/** Whether the window still runs at `atMs`. @param {UsageWindow} window @param {number} atMs */
function current(window, atMs) {
  const end = window.resets_at_ms ?? (window.window_minutes === null ? null : window.observed_at_ms + window.window_minutes * 60_000);
  return end === null || end > atMs;
}

/** @param {UsageWindow | null} window @param {number} atMs @returns {WindowState} */
function windowState(window, atMs) {
  if (window === null) return { kind: "missing" };
  const used = window.used_percent;
  if (!Number.isFinite(used) || used < 0 || used > 100) return { kind: "invalid" };
  if (!current(window, atMs)) return { kind: "reset" };
  return { kind: "used", percent: used, resetIn: window.resets_at_ms === null ? null : window.resets_at_ms - atMs };
}

/** A window's share, keeping a partial reading distinct from empty and full.
 * @param {number} percent @param {0 | 1} digits
 */
function usageShare(percent, digits) {
  const text = fixed(percent, digits);
  if (digits === 0) return wholePercent(text, percent > 0 && percent < 100);
  if (percent > 0 && text === "0.0") return "<0.1%";
  if (percent < 100 && text === "100.0") return ">99.9%";
  return `${text}%`;
}

/** The period a reached limit's reason names (crates/ttam-core/src/model.rs, Period::named_by). @param {string} reason @returns {Period | null} */
function periodNamed(reason) {
  const words = asciiLower(trim(reason));
  const named = words.endsWith("_limit") ? words.slice(0, -"_limit".length) : words;
  if (["weekly", "secondary", "seven_day", "week"].includes(named)) return WEEK;
  if (["primary", "five_hour", "5h", "session"].includes(named)) return SESSION;
  return null;
}

/** @param {string} reason */
function limitText(reason) {
  const text = clean(trim(reason));
  const period = periodNamed(text);
  if (period !== null) return period === WEEK ? "weekly limit" : "5h limit";
  if (text === "") return "limit reached";
  return text.replaceAll("_", " ");
}

/**
 * A credit balance as the terminal shows it (crates/ttam/src/ui/plan.rs, credit_balance): a
 * number rounded half away from zero on its written digits, with thousands
 * separators from five digits; anything else as the provider wrote it.
 * @param {string} text
 */
export function creditBalance(text) {
  const raw = trim(text);
  const negative = raw.startsWith("-");
  const body = negative ? raw.slice(1) : raw.startsWith("+") ? raw.slice(1) : raw;
  const e = body.search(/[eE]/);
  const [mantissa, exponent] = e === -1 ? [body, null] : [body.slice(0, e), body.slice(e + 1)];
  const point = mantissa.indexOf(".");
  const [int, frac] = point === -1 ? [mantissa, ""] : [mantissa.slice(0, point), mantissa.slice(point + 1)];
  const digits = (/** @type {string} */ s) => /^[0-9]*$/.test(s);
  if ((int === "" && frac === "") || !digits(int) || !digits(frac)) return clean(raw);
  let shift = 0;
  if (exponent !== null) {
    // The terminal parses the exponent as a 64-bit integer, leading zeros and
    // all; every value it keeps is within ±1000, where a double is exact.
    const unsigned = exponent.replace(/^[+-]/, "");
    if (unsigned === "" || !digits(unsigned)) return clean(raw);
    shift = Number(exponent);
    if (!(shift >= -1000 && shift <= 1000)) return clean(raw);
  }
  const all = int + frac;
  const at = int.length + shift;
  let whole;
  let next;
  if (at <= 0) {
    whole = ["0"];
    next = at === 0 ? all[0] : undefined;
  } else {
    whole = Array.from(all.slice(0, at).padEnd(at, "0"));
    next = all[at];
  }
  if (next !== undefined && next >= "5") {
    let index = whole.length;
    for (;;) {
      if (index === 0) {
        whole.unshift("1");
        break;
      }
      index -= 1;
      if (whole[index] === "9") whole[index] = "0";
      else {
        whole[index] = String(Number(whole[index]) + 1);
        break;
      }
    }
  }
  const first = whole.findIndex((d) => d !== "0");
  const kept = whole.slice(first === -1 ? whole.length - 1 : first).join("");
  const grouped = groupedDigits(kept);
  return !negative || kept === "0" ? grouped : `-${grouped}`;
}

/** @param {AccountUsage} account */
function creditsCell(account) {
  const credits = account.status.credits;
  if (credits === null) return null;
  if (credits.unlimited) return "unlimited";
  const balance = credits.balance === null ? "" : trim(credits.balance);
  if (balance !== "") return creditBalance(balance);
  return credits.has_credits ? "yes" : null;
}

/** @param {AccountUsage} account */
const canSpend = (account) => account.status.credits !== null && (account.status.credits.has_credits || account.status.credits.unlimited);

/**
 * A Claude account's resets item (crates/ttam/src/ui/plan.rs, ResetsCell): the resets it can
 * use and how long until the first ends, while the count read still holds.
 * `kept` when the latest read failed or asked nothing.
 * @param {AccountUsage} account @param {number} atMs
 * @returns {{ count: number, ends: string | null, kept: boolean } | null}
 */
function resetsCell(account, atMs) {
  const resets = account.reset_credits;
  const reading = resets?.reading ?? null;
  if (resets === null || reading === null) return null;
  const end = reading.next_expires_at_ms;
  // Once the next one has expired, the count read before can be too high.
  if (end !== null && end <= atMs) return null;
  const count = reading.available;
  return { count, ends: end === null || count === 0 ? null : ` · ${age(end - atMs)}`, kept: resets.error !== null || resets.unavailable !== null };
}

/** @param {NonNullable<ReturnType<typeof resetsCell>>} cell @returns {Seg[]} */
function resetsSegs(cell) {
  const role = cell.kept ? "dim" : cell.count === 0 ? "subtle" : "green";
  return [seg(String(cell.count), role), ...(cell.ends === null ? [] : [seg(cell.ends, "dim")])];
}

/** @param {AccountUsage} account */
function extraCell(account) {
  if (account.status.extra_usage === null) return null;
  const extra = clean(trim(account.status.extra_usage));
  const short = extra.startsWith("extra usage ") ? extra.slice("extra usage ".length) : extra;
  const text = short === "enabled" ? "on" : short === "disabled" ? "off" : short;
  return text === "" ? null : text;
}

/** What Rust's `f64::from_str` reads. */
const RUST_FLOAT = /^[+-]?(?:(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:[eE][+-]?[0-9]+)?|inf|infinity|nan)$/i;

/** A share used by severity, like the meters. @param {string} text */
function extraRole(text) {
  if (text === "off") return "shade";
  if (text === "on") return "green";
  const number = text.endsWith("%") ? text.slice(0, -1) : null;
  if (number === null || !RUST_FLOAT.test(number)) return "subtle";
  const lower = number.toLowerCase().replace(/^\+/, "");
  const value = lower.endsWith("nan") ? NaN : lower.endsWith("inf") || lower.endsWith("infinity") ? (lower.startsWith("-") ? -Infinity : Infinity) : Number(number);
  return severity(value / 100);
}

/** @param {string | null} plan */
function tierLabel(plan) {
  const text = plan === null ? "" : trim(plan);
  if (text === "") return "—";
  const lower = text.toLowerCase();
  if (["prolite", "pro_lite", "pro-lite"].includes(lower)) return "Pro Lite";
  if (["plus", "pro", "team", "business", "enterprise", "free", "edu", "max"].includes(lower)) return lower[0]?.toUpperCase() + lower.slice(1);
  return clean(text);
}

/**
 * Each state of a home's reading (crates/ttam/src/ui/plan.rs, State): its mark and role,
 * and its word in full and compact. A sign-in this page does not know is
 * still one TTAM did not use.
 */
const STATES = {
  live: { mark: "●", role: "green", full: "live", short: "live" },
  unseen: { mark: "!", role: "yellow", full: "unseen", short: "unseen" },
  refused: { mark: "!", role: "yellow", full: "refused", short: "refused" },
  failed: { mark: "!", role: "yellow", full: "failed", short: "failed" },
  expired: { mark: "⊘", role: "dim", full: "expired", short: "expired" },
  no_account: { mark: "⊘", role: "dim", full: "no account", short: "no account" },
  sign_in_not_read: { mark: "⊘", role: "dim", full: "sign-in not read", short: "not read" },
  not_shown: { mark: "⊘", role: "dim", full: "account not shown", short: "not shown" },
  not_used: { mark: "⊘", role: "dim", full: "not used", short: "not used" },
  cached: { mark: "○", role: "dim", full: "cached", short: "" },
  no_plan: { mark: "⊘", role: "dim", full: "no plan usage", short: "no plan" },
  asking: { mark: "◌", role: "dim", full: "asking", short: "asking" },
  not_read: { mark: "—", role: "shade", full: "not read", short: "not read" },
};
/** @typedef {keyof typeof STATES} State */

/** The state of each `unusable_sign_in` this page knows. @type {ReadonlyMap<string, State>} */
const UNUSABLE = new Map([["expired", "expired"], ["names_no_account", "no_account"], ["not_read_here", "sign_in_not_read"], ["overridden_by_settings", "not_shown"]]);

/** The first state that holds, in this order. @param {AccountUsage} entry @param {readonly Home[]} homes @returns {State} */
function stateOf(entry, homes) {
  const { status } = entry;
  if (status.live) return "live";
  if (homes.some((home) => home.id === entry.home_id && home.present === null)) return "unseen";
  if (status.retry_at_ms !== null) return "refused";
  if (status.error !== null) return "failed";
  const why = status.unusable_sign_in;
  if (why !== null) return UNUSABLE.get(why) ?? "not_used";
  if (entry.observed_at_ms !== null) return "cached";
  if (status.unavailable !== null) return "no_plan";
  return status.refreshing ? "asking" : "not_read";
}

/** The state in full or compact words, with the reading's age where it has one. @param {State} state @param {number | null} readMs @param {boolean} full @returns {Seg[]} */
function stateSegs(state, readMs, full) {
  const { mark, role, full: long, short } = STATES[state];
  const word = full ? long : short;
  /** @type {Seg[]} */
  const segs = [seg(mark, role)];
  if (word !== "" && !(state === "live" && readMs !== null)) segs.push(seg(` ${word}`, role));
  if (readMs !== null) segs.push(seg(`${full && state !== "live" && state !== "cached" ? " · cached " : " "}${readAge(readMs)}`, "dim"));
  return segs;
}

/** A reading's age beside its state, in whole minutes. @param {number} ms */
const readAge = (ms) => (ms < 60_000 ? "0m" : age(ms));

/**
 * One account (crates/ttam/src/ui/plan.rs, Account): its homes in listed order with
 * their states, and the one read most recently, whose entry it shows.
 * @typedef {{ homes: { entry: AccountUsage, state: State }[], shown: number }} Account
 */

/** @param {Account} account */
const shownOf = (account) => /** @type {{ entry: AccountUsage, state: State }} */ (account.homes[account.shown]);

/** Entries with the same `same_account` are one account, at the place of the first. @param {readonly AccountUsage[]} entries @param {readonly Home[]} homes @returns {Account[]} */
function accountsOf(entries, homes) {
  /** @type {Account[]} */
  const accounts = [];
  for (const entry of entries) {
    const home = { entry, state: stateOf(entry, homes) };
    const same = entry.same_account;
    const joint = same === null ? undefined : accounts.find((a) => a.homes[0]?.entry.same_account === same);
    if (joint === undefined) {
      accounts.push({ homes: [home], shown: 0 });
      continue;
    }
    if (optional(entry.observed_at_ms, shownOf(joint).entry.observed_at_ms, (x, y) => x - y) > 0) joint.shown = joint.homes.length;
    joint.homes.push(home);
  }
  return accounts;
}

/** A window read this long or longer before its entry's reading is older than the entry's state says. */
const OLDER_MS = 5 * 60_000;

/** When a window was read well before the entry's reading, its own read time. @param {AccountUsage} entry @param {UsageWindow} window */
function windowLag(entry, window) {
  const read = entry.observed_at_ms;
  return read !== null && window.observed_at_ms + OLDER_MS <= read ? window.observed_at_ms : null;
}

/**
 * Only the collector can associate a reason with its window before it merges records.
 * @param {UsageWindow} window @param {number} atMs
 * @returns {string | null}
 */
function reachedReason(window, atMs) {
  return current(window, atMs) ? window.limited : null;
}

/** How much of its length a window had behind it when it was read (crates/ttam/src/ui/plan.rs, passed). @param {UsageWindow} window */
function passedOf(window) {
  if (window.window_minutes === null || window.resets_at_ms === null) return null;
  const length = window.window_minutes * 60_000;
  const left = window.resets_at_ms - window.observed_at_ms;
  return length > 0 && left >= 0 && left <= length ? (length - left) / length : null;
}

/** A share of the time in whole percent, never none or all of it (crates/ttam/src/ui/plan.rs, whole_share). @param {number} share */
function wholeShare(share) {
  const percent = fixed(share * 100, 0);
  return percent === "0" ? "under 1%" : percent === "100" ? "over 99%" : `${percent}%`;
}

/** What floating point can add to the difference of two shares (crates/ttam-core/src/model.rs, SHARE_ERROR). */
const SHARE_ERROR = 1e-6;

/**
 * When a window runs out at its rate, where that is well before its reset
 * and no limit stops its use until later, and the time the rate was taken
 * over, null for its average so far (crates/ttam/src/ui/plan.rs, runs_out).
 * @param {AccountUsage} entry @param {UsageWindow} window @param {number} atMs
 * @returns {{ at: number, over: number | null } | null}
 */
function runsOut(entry, window, atMs) {
  const { window_minutes: minutes, resets_at_ms: reset, used_percent: used } = window;
  if (minutes === null || reset === null || used >= 100 || ownLimit(entry) !== null) return null;
  const tenth = minutes * 6_000;
  const start = reset - 10 * tenth;
  const usedFor = window.observed_at_ms - start;
  const earlier = kindOf(window.kind) === "session" ? window.earlier : null;
  const over = earlier === null ? null : window.observed_at_ms - earlier.observed_at_ms;
  const gained = used - (earlier?.used_percent ?? 0);
  const at = window.observed_at_ms + Math.round(((over ?? usedFor) * (100 - used)) / gained);
  // Half of two points more in the last hour can be rounding.
  if (usedFor < tenth || gained <= (earlier === null ? 0 : 2 + SHARE_ERROR) || at <= atMs || at >= reset - tenth) return null;
  const scope = scopeOf(window);
  const stops = (/** @type {UsageWindow} */ w) =>
    (scopeOf(w) === null || sameScope(scopeOf(w), scope)) && spent(w, atMs) && (w.resets_at_ms === null || w.resets_at_ms > at);
  return entry.windows.some(stops) ? null : { at, over };
}

/** `, +18.0% in 48m`: how much was used since the reading of the last hour, never rounded to nothing or all (crates/ttam/src/ui/plan.rs, recent_use). @param {UsageWindow} window */
function recentUse(window) {
  if (window.earlier === null) return "";
  const gained = Math.max(window.used_percent - window.earlier.used_percent, 0);
  const percent = fixed(gained, 1);
  const said = percent === "0.0" && gained > SHARE_ERROR ? "under 0.1%" : percent === "100.0" && gained < 100 - SHARE_ERROR ? "over 99.9%" : `+${percent}%`;
  return `, ${said} in ${age(window.observed_at_ms - window.earlier.observed_at_ms)}`;
}

/** Whether nothing is left of a running window. @param {UsageWindow} window @param {number} atMs */
const spent = (window, atMs) => (window.limited !== null || window.used_percent >= 100) && current(window, atMs);

/** A window's copy expires with the window. @param {AccountUsage} entry */
const ownLimit = (entry) => entry.status.limit_from_window ? null : entry.status.limited;

const METER = 10;

/** How every reason for an expired sign-in begins (crates/ttam-core/src/token_usage.rs, EXPIRED). */
const EXPIRED = "Sign-in expired";

/** What an unusable sign-in's state says on one line (crates/ttam/src/ui/plan.rs, unusable_text). @param {AccountUsage} entry */
function unusableText(entry) {
  const why = entry.status.unusable_sign_in;
  // The reason is in the note beside a reading, else in place of one.
  const reason = entry.status.unavailable ?? entry.note;
  if (why === "names_no_account") return "sign-in names no account, so it is not asked";
  if (why === "not_read_here" || why === "overridden_by_settings") return clean(trim(reason ?? "The sign-in may be kept where TTAM does not read it."));
  if (why !== "expired") return null;
  // An expired sign-in's reason says what renews it in its first sentence
  // (crates/ttam-core/src/token_usage.rs, expired_clause).
  const clause = reason !== null && reason.startsWith(EXPIRED) ? (reason.split(". ")[0] ?? EXPIRED).replace(/\.+$/, "") : EXPIRED;
  return clean(`s${clause.slice(1)}`);
}

/**
 * The reason line (crates/ttam/src/ui/blocks.rs, reason): why the home could not be
 * looked at or its sign-in is not used, and for an entry without a reading
 * why it has none.
 * @param {AccountUsage} entry @param {State} state @param {number} atMs
 */
function reasonOf(entry, state, atMs) {
  const text = (/** @type {string | null} */ t) => (t === null || clean(trim(t)) === "" ? null : clean(trim(t)));
  const error = text(entry.status.error);
  if (state === "unseen") return error ?? text(entry.note);
  if (state === "expired" || state === "no_account" || state === "sign_in_not_read" || state === "not_shown" || state === "not_used") return unusableText(entry);
  if (entry.observed_at_ms !== null) return null;
  if (state === "refused") {
    const at = waitsUntil(entry, atMs);
    const parts = [...(at === null ? [] : [`May ask again in ${age(at - atMs)}`]), ...(error === null ? [] : [error])];
    return parts.length === 0 ? null : parts.join(" · ");
  }
  if (state === "failed") return error;
  if (state === "no_plan") return text(entry.status.unavailable);
  return text(entry.note);
}

/** The meter with `│` in the cell its window had reached when it was read. @param {Seg[]} meter @param {number | null} passed @returns {Seg[]} */
function tick(meter, passed) {
  if (passed === null) return meter;
  const at = Math.min(Math.floor(passed * METER), METER - 1);
  let x = 0;
  return meter.flatMap(([text, ...style]) => {
    const start = x;
    x += text.length;
    if (at < start || at >= x) return [/** @type {Seg} */ ([text, ...style])];
    return [/** @type {Seg} */ ([text.slice(0, at - start), ...style]), seg("│", "text", "drawn"), /** @type {Seg} */ ([text.slice(at - start + 1), ...style])];
  });
}

/** `title` names a scoped limit whole, and `out` is the time until it runs out at its rate so far. @typedef {{ mark: Seg, label: string, title: string | null, out: string | null, figure: Seg[] }} Limit */

/** A limit line before its label is fitted. @param {AccountUsage} entry @param {string} label @param {string | null} title @param {UsageWindow | null} window @param {number} atMs @returns {Limit} */
function limitOf(entry, label, title, window, atMs) {
  const reached = window !== null && reachedReason(window, atMs) !== null;
  const state = windowState(window, atMs);
  const dashed = seg("╌".repeat(METER), "track", "drawn");
  /** @type {[Seg[], Seg, Seg]} */
  let parts;
  if (state.kind === "used") {
    const share = usageShare(state.percent, 0).padStart(4);
    parts = [tick(meter(state.percent / 100, METER), window === null || reached ? null : passedOf(window)), reached ? seg(share, "text", "bold") : seg(share, "text"), seg((state.resetIn === null ? "" : age(state.resetIn)).padEnd(5), "dim")];
  } else if (state.kind === "reset") parts = [[seg("━".repeat(METER), "track", "drawn")], seg("   –", "shade"), seg("reset", "shade")];
  else parts = [[dashed], state.kind === "missing" ? seg("   —", "shade") : seg("   ?", "dim"), blank("     ")];
  const marked = state.kind === "used" || state.kind === "invalid";
  const older = window !== null && windowLag(entry, window) !== null;
  const out = window === null ? null : runsOut(entry, window, atMs);
  return {
    mark: marked && reached ? seg("✗ ", "red", "bold") : marked && older ? seg("○ ", "dim") : blank("  "),
    label,
    title,
    out: out === null ? null : age(out.at - atMs),
    figure: [blank(" "), ...parts[0], blank(" "), parts[1], blank(" "), parts[2]],
  };
}

/**
 * One account's block (crates/ttam/src/ui/blocks.rs, Block): its head's parts, a line
 * per limit, the account's own reached limit, its extras and its reason.
 * @param {Account} account @param {readonly Writer[]} writers @param {readonly ProviderInfo[]} providers @param {number} atMs
 */
function blockOf(account, writers, providers, atMs) {
  const { entry, state } = shownOf(account);
  const read = entry.observed_at_ms;
  /** @type {{ period: Period, limit: Limit }[]} */
  const limits = [];
  if (read !== null) {
    for (const period of ownPeriods(entry)) {
      const window = windowFor(entry, null, period);
      limits.push({ period, limit: limitOf(entry, window === null ? periodName(period) : limitLabel(entry, window), null, window, atMs) });
    }
    for (const scope of scopes(entry)) {
      for (const window of windowsOf(entry, scope)) {
        limits.push({ period: periodOf(window), limit: limitOf(entry, limitLabel(entry, window), `${scope} ${periodText(entry, window)}`, window, atMs) });
      }
    }
    // Stable: within a period the account-wide limit, then the scopes in their order.
    limits.sort((a, b) => comparePeriods(a.period, b.period));
  }
  /** @type {Seg[][]} */
  const extras = [];
  const resets = resetsCell(entry, atMs);
  if (resets !== null) extras.push([seg("resets ", "dim"), ...resetsSegs(resets)]);
  const extra = extraCell(entry);
  if (extra !== null) extras.push([seg("extra ", "dim"), seg(extra, extraRole(extra))]);
  const credits = creditsCell(entry);
  if (credits !== null) extras.push([seg("credits ", "dim"), seg(credits, canSpend(entry) ? "green" : "subtle")]);
  const own = ownLimit(entry);
  const names = account.homes.map((home) => homeName(providerOf(providers, home.entry.provider), home.entry.profile));
  return {
    /** The block's own name across snapshots: its homes' ids. */
    key: JSON.stringify(account.homes.map((home) => home.entry.home_id)),
    provider: entry.provider,
    names,
    plan: entry.plan === null || trim(entry.plan) === "" ? null : tierLabel(entry.plan),
    asking: state !== "asking" && account.homes.some((home) => home.entry.status.refreshing),
    state: stateSegs(state, read === null ? null : Math.max(atMs - read, 0), true),
    /** The state in words, for a screen reader. */
    spoken: `${STATES[state].full}${read === null ? "" : `, read ${readAge(Math.max(atMs - read, 0))} ago`}`,
    lines: limits.map((l) => l.limit),
    own: own === null ? null : `account · ${limitText(own)}`,
    extras,
    reason: reasonOf(entry, state, atMs),
    /** What the terminal's `U` panel says of the account, which the block shows when it is open. */
    details: detailsOf(account, writers, providers, atMs),
  };
}

/** @typedef {ReturnType<typeof blockOf>} Block */

/** PLAN: each account's block. @param {Table} table @param {readonly ProviderInfo[]} providers @param {number} atMs */
export function planPane(table, providers, atMs) {
  const { account_usage: entries, homes } = table.snapshot;
  const writers = writersOf(table);
  return { blocks: accountsOf(entries, homes).map((account) => blockOf(account, writers, providers, atMs)) };
}

/** A session, and what it and its subagents wrote in each home. @typedef {{ name: string, parts: readonly (Output & { home_id: string })[], end: number }} Writer */

/** Every session of the last hour, also those that ended. @param {Table} table @returns {Writer[]} */
function writersOf({ snapshot: { agents, captured_at_ms: end, ended_sessions: ended }, parentOf }) {
  const nameOf = (/** @type {string} */ name) => truncate(clean(trim(name)), 24);
  // Without parts its own home has all of it.
  const partsOf = (/** @type {string} */ home_id, /** @type {Output & Pick<EndedSession, "output_by_home">} */ output) =>
    output.output_by_home.length > 0 ? output.output_by_home : [{ ...output, home_id }];
  return [
    ...agents.filter((_, index) => parentOf(index) === undefined).map(({ home_id, name, usage }) => ({ name: nameOf(name), parts: partsOf(home_id, usage), end })),
    ...ended.map((session) => ({ name: `${nameOf(session.name)} (ended)`, parts: partsOf(session.home_id, session), end })),
  ];
}

/**
 * Who wrote on an account in the last hour (crates/ttam/src/ui/plan.rs, writers): all its
 * tokens, and the share of each session that wrote most of them or whose agents did.
 * @param {Account} account @param {readonly Writer[]} writers
 */
function writersText(account, writers) {
  const all = together();
  /** @type {{ name: string, wrote: number }[]} */
  const wrote = [];
  for (const { name, parts, end } of writers) {
    const here = parts.filter((part) => account.homes.some(({ entry }) => entry.home_id === part.home_id));
    for (const part of here) addTokens(all, part, end);
    const sum = here.reduce((sum, part) => sum + (part.output_last_hour ?? 0), 0);
    if (sum > 0) wrote.push({ name, wrote: sum });
  }
  const total = all.wrote;
  if (total === null) return null;
  const share = (/** @type {number} */ part) => wholePercent(String(Math.round((part / total) * 100)), part < total);
  wrote.sort((a, b) => b.wrote - a.wrote || byCodePoint(a.name, b.name));
  // One more takes no more room than to say that there is one.
  const named = wrote.length > 4 ? 3 : 4;
  const others = wrote.slice(named);
  return [
    `${tokens(total)} tokens in ${countedIn(all) ?? "1h"}`,
    ...wrote.slice(0, named).map((one) => `${one.name} ${share(one.wrote)}`),
    ...(others.length > 0 ? [`${others.length} others ${share(others.reduce((sum, one) => sum + one.wrote, 0))}`] : []),
  ].join(" · ");
}

/**
 * The main limit of an account (crates/ttam/src/ui/plan.rs, main_window): the week, then
 * the month, then any other period, then five hours, the account-wide window
 * before a scoped one, and among scoped ones the provider's first.
 * @param {AccountUsage} entry
 */
function mainWindow(entry) {
  const rank = (/** @type {UsageWindow} */ w) => ["weekly", "monthly", "other", "session"].indexOf(kindOf(w.kind));
  /** @param {UsageWindow} a @param {UsageWindow} b */
  const compare = (a, b) => rank(a) - rank(b) || Number(a.scope !== null) - Number(b.scope !== null) || (kindOf(a.kind) === "other" ? comparePeriods(periodOf(a), periodOf(b)) : 0);
  return entry.windows.reduce((/** @type {UsageWindow | null} */ best, w) => (best === null || compare(w, best) < 0 ? w : best), null);
}

/**
 * What a group line of AGENTS says of its home's account (crates/ttam/src/ui/plan.rs,
 * GroupUsage): the main limit's label, its share and reset, the state, the
 * other reached limits, and the account's other homes.
 * @param {Account} account @param {string} homeId @param {readonly ProviderInfo[]} providers @param {number} atMs
 */
function groupUsageOf(account, homeId, providers, atMs) {
  const { entry, state: own } = shownOf(account);
  const main = mainWindow(entry);
  const reached = main !== null && reachedReason(main, atMs) !== null;
  const state = windowState(main, atMs);
  /** @type {[Seg, Seg]} */
  let figure;
  if (state.kind === "used") {
    const role = severity(state.percent / 100);
    const share = usageShare(state.percent, 0).padStart(4);
    figure = [reached ? seg(share, role, "bold") : seg(share, role), seg((state.resetIn === null ? "" : age(state.resetIn)).padEnd(5), "dim")];
  } else if (state.kind === "reset") figure = [seg("   –", "shade"), seg("reset", "shade")];
  else figure = [state.kind === "invalid" ? seg("   ?", "dim") : blank("    "), blank("     ")];
  // A main limit read well before the reading is as old as itself, also where it is reached.
  const lag = main === null ? null : windowLag(entry, main);
  const [shown, readAt] = lag === null ? [own, entry.observed_at_ms] : [/** @type {State} */ ("cached"), lag];
  const readMs = readAt === null ? null : Math.max(atMs - readAt, 0);
  const asking = own !== "asking" && account.homes.some((home) => home.entry.status.refreshing);
  /** @type {string[]} */
  const limits = [];
  const others = entry.windows.filter((w) => w !== main && reachedReason(w, atMs) !== null).map((w) => scopeOf(w) ?? periodText(entry, w));
  for (const name of others) if (!limits.some((prior) => sameScope(prior, name))) limits.push(name);
  if (ownLimit(entry) !== null) limits.unshift("account");
  const homes = account.homes.filter((home) => home.entry.home_id !== homeId).map((home) => homeName(providerOf(providers, home.entry.provider), home.entry.profile));
  const [first] = homes;
  return {
    label: main === null ? null : { reached, text: limitLabel(entry, main) },
    share: figure[0],
    reset: figure[1],
    state: [...(asking ? [seg("◌ ", "dim")] : []), ...stateSegs(shown, readMs, true)],
    note: limits.length === 0 ? [] : [seg(`✗ ${limits[0]}`, "red", "bold"), ...(limits.length > 1 ? [seg(` +${limits.length - 1}`, "dim")] : [])],
    cue: first === undefined ? null : homes.length === 1 ? `also ${first}` : `also ${first} +${homes.length - 1}`,
  };
}

/** @typedef {ReturnType<typeof groupUsageOf>} GroupUsage */

/** Each home's group line usage, by home id. @param {Snapshot} snapshot @param {readonly ProviderInfo[]} providers @param {number} atMs @returns {Map<string, GroupUsage>} */
export function groupUsages(snapshot, providers, atMs) {
  const accounts = accountsOf(snapshot.account_usage, snapshot.homes);
  /** @type {Map<string, GroupUsage>} */
  const usages = new Map();
  for (const { home_id: home } of snapshot.account_usage) {
    const account = accounts.find((a) => a.homes.some((h) => h.entry.home_id === home));
    if (account !== undefined && !usages.has(home)) usages.set(home, groupUsageOf(account, home, providers, atMs));
  }
  return usages;
}

/** The last instant the terminal's calendar dates: 9999-12-31 23:59:59.999 UTC. */
const LAST_DATED_MS = 253_402_300_799_999;

/** `2026-11-14 02:30 UTC`. @param {number} ms */
function absoluteUtc(ms) {
  if (ms > LAST_DATED_MS) return "unknown time";
  const at = new Date(ms);
  const two = (/** @type {number} */ n) => String(n).padStart(2, "0");
  return `${String(at.getUTCFullYear()).padStart(4, "0")}-${two(at.getUTCMonth() + 1)}-${two(at.getUTCDate())} ${two(at.getUTCHours())}:${two(at.getUTCMinutes())} UTC`;
}

/**
 * What is known of a Claude account's usage resets, in words (crates/ttam/src/ui/plan.rs,
 * resets_text, as the `U` panel asks it).
 * @param {AccountUsage} account @param {number} atMs
 */
function resetsText(account, atMs) {
  const resets = account.reset_credits;
  if (resets === null) return null;
  const words = (/** @type {string} */ t) => clean(trim(t));
  const { reading, error, unavailable } = resets;
  if (reading === null) return error !== null ? `unknown: ${words(error)}` : unavailable !== null ? words(unavailable) : null;
  const end = reading.next_expires_at_ms;
  /** @type {string[]} */
  const facts = [];
  if (end !== null && end <= atMs) facts.push(`${reading.available} available when read`, "one has expired since");
  else if (reading.available === 0) facts.push("none available");
  else facts.push(`${reading.available} available`, ...(end === null ? [] : [`next expires in ${age(end - atMs)} (${absoluteUtc(end)})`]));
  facts.push(`read ${age(atMs - reading.observed_at_ms)} ago`);
  if (error !== null) facts.push(`refresh failed: ${words(error)}`);
  else if (unavailable !== null) facts.push(`now: ${words(unavailable)}`);
  return facts.join(" · ");
}

/**
 * The windows' reached limits after a state, each once.
 * @param {AccountUsage} entry @param {number} atMs @returns {Seg[]}
 */
function reachedSegs(entry, atMs) {
  /** @type {string[]} */
  const texts = [];
  const reasons = entry.windows.flatMap((w) => {
    const reason = reachedReason(w, atMs);
    return reason === null ? [] : [reason];
  });
  for (const reason of reasons) {
    const text = limitText(reason);
    if (!texts.includes(text)) texts.push(text);
  }
  return texts.flatMap((text) => [seg(" · ", "dim"), seg(`✗ ${text}`, "red", "bold")]);
}

/**
 * Until when TTAM asks a home's provider nothing, while that is a second ahead or more.
 * @param {AccountUsage} entry @param {number} atMs
 */
function waitsUntil(entry, atMs) {
  const until = entry.status.retry_at_ms;
  return until !== null && until >= atMs + 1000 ? until : null;
}

/**
 * Why a home's latest read gave nothing, and when TTAM may ask again: the line's label, then its
 * text (crates/ttam/src/ui/plan.rs, trouble).
 * @param {AccountUsage} entry @param {number} atMs @returns {[string, string] | null}
 */
function troubleOf(entry, atMs) {
  const error = entry.status.error === null ? null : clean(trim(entry.status.error));
  const at = waitsUntil(entry, atMs);
  const again = at === null ? null : `TTAM may ask again from ${absoluteUtc(at)}, in ${age(at - atMs)}.`;
  if (error !== null) return ["error", again === null ? error : `${error} ${again}`];
  return again === null ? null : ["retry", again];
}

/** Whether two homes have the same answer about their account's usage resets. @param {AccountUsage} a @param {AccountUsage} b */
function sameResets(a, b) {
  const [x, y] = [a.reset_credits, b.reset_credits];
  if (x === null || y === null) return x === y;
  const count = x.reading?.available === y.reading?.available && x.reading?.next_expires_at_ms === y.reading?.next_expires_at_ms;
  return count && x.error === y.error && x.unavailable === y.unavailable;
}

/** What a home's reading has to add, or why there is none. @param {AccountUsage} entry */
function noteOf(entry) {
  const note = entry.note ?? entry.status.unavailable;
  return note === null ? null : clean(note);
}

/**
 * What the terminal's `U` panel says of one account (crates/ttam/src/ui/plan.rs,
 * account_details): each line's label, `null` for a line of its own, and
 * its segments.
 * @param {Account} account @param {readonly Writer[]} writers @param {readonly ProviderInfo[]} providers @param {number} atMs
 * @returns {[string | null, Seg[]][]}
 */
function detailsOf(account, writers, providers, atMs) {
  const { entry, state } = shownOf(account);
  const stamp = (/** @type {number} */ at) => `${age(atMs - at)} ago (${absoluteUtc(at)})`;
  const nameOf = (/** @type {AccountUsage} */ e) => homeName(providerOf(providers, e.provider), e.profile);
  /** @type {[string | null, Seg[]][]} */
  const lines = [[null, [seg(account.homes.map((home) => nameOf(home.entry)).join(" + "), "bright"), seg(`  ${tierLabel(entry.plan)}`, "subtle")]]];
  const asking = state !== "asking" && account.homes.some((home) => home.entry.status.refreshing);
  // The read line gives a live reading's age.
  const read = entry.observed_at_ms;
  const readMs = read === null || state === "live" ? null : Math.max(atMs - read, 0);
  lines.push(["status", [...(asking ? [seg("◌ ", "dim")] : []), ...stateSegs(state, readMs, true), ...reachedSegs(entry, atMs)]]);
  const field = (/** @type {string} */ label, /** @type {string} */ text, /** @type {string} */ role) => lines.push([label, [seg(text, role)]]);
  const own = ownLimit(entry);
  if (own !== null) field("account", `✗ ${limitText(own)}`, "red");
  const trouble = troubleOf(entry, atMs);
  if (trouble !== null) field(trouble[0], trouble[1], "yellow");
  const windowLine = (/** @type {string} */ label, /** @type {UsageWindow | null} */ window) => {
    const shown = windowState(window, atMs);
    const resetAt = window?.resets_at_ms ?? null;
    const at = resetAt === null ? "" : absoluteUtc(resetAt);
    let text;
    if (shown.kind === "missing") text = "no reading";
    else if (shown.kind === "invalid") text = "unreadable percentage";
    else if (shown.kind === "reset") text = resetAt === null ? "reset since the reading · reset time unknown" : `window restarted at ${at} · the cached figure no longer applies`;
    else if (window === null || shown.resetIn === null) text = `${usageShare(shown.percent, 1)} used · reset time unknown`;
    else {
      const passed = passedOf(window);
      const out = runsOut(entry, window, atMs);
      text = `${usageShare(shown.percent, 1)} used${recentUse(window)}${passed === null ? "" : `, ${wholeShare(passed)} of the time passed`} · resets in ${age(shown.resetIn)} (${at})`;
      if (out !== null) {
        const rate = out.over === null ? "its average rate" : `its rate over ${age(out.over)}`;
        text += ` · at ${rate} runs out in ${age(out.at - atMs)} (${absoluteUtc(out.at)})`;
      }
    }
    if (window !== null) {
      const reason = reachedReason(window, atMs);
      if (reason !== null) text += ` · limited: ${limitText(reason)}`;
      const earlier = windowLag(entry, window);
      if (earlier !== null) text += ` · read ${stamp(earlier)}, before the account's reading`;
    }
    field(label, text, "text");
  };
  for (const period of ownPeriods(entry)) {
    const window = windowFor(entry, null, period);
    windowLine(window === null ? periodName(period) : periodText(entry, window), window);
  }
  for (const scope of scopes(entry)) {
    lines.push([null, [seg(scope, "subtle")]]);
    for (const window of windowsOf(entry, scope)) windowLine(`  ${periodText(entry, window)}`, window);
  }
  const wrote = writersText(account, writers);
  if (wrote !== null) field("wrote", wrote, "text");
  if (read !== null) field("read", stamp(read), "subtle");
  field("source", clean(entry.source), "subtle");
  // Each home of a shared account, with its own state, time and source, and what the lines of the
  // home shown leave out.
  if (account.homes.length > 1) {
    account.homes.forEach((home, index) => {
      const said = stateSegs(home.state, null, true)
        .map((s) => s[0])
        .join("");
      const at = home.entry.observed_at_ms;
      const parts = [nameOf(home.entry), said, ...(at === null ? [] : [`read ${stamp(at)}`]), clean(home.entry.source)];
      if (index !== account.shown) {
        const why = troubleOf(home.entry, atMs);
        if (why !== null) parts.push(why[1]);
        const note = noteOf(home.entry);
        // A note beside a reading only describes it.
        if (note !== null && home.state !== "live" && home.state !== "cached") parts.push(note);
        // The same answer from two homes is said once.
        const resets = resetsText(home.entry, atMs);
        if (resets !== null && !sameResets(home.entry, entry)) parts.push(`resets: ${resets}`);
      }
      field(index === 0 ? "homes" : "", parts.join(" · "), "subtle");
    });
  }
  const credits = creditsCell(entry);
  if (credits !== null) field("credits", credits, "subtle");
  const resets = resetsText(entry, atMs);
  if (resets !== null) field("resets", resets, "subtle");
  if (entry.status.extra_usage !== null) {
    const extra = clean(trim(entry.status.extra_usage));
    field("extra", extra.startsWith("extra usage ") ? extra.slice("extra usage ".length) : extra, "subtle");
  }
  // Why an account without a reading has none, which the status line only names.
  const note = noteOf(entry);
  if (note !== null) field("note", note, "dim");
  return lines;
}
