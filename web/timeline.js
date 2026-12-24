// TIMELINE as the terminal writes it (crates/ttam/src/ui/timeline.rs): what
// each row of AGENTS did in the last hour, as a strip of cells, with the
// time it worked, the time it waited and the tokens it wrote. app.css shows
// the strip that fits the pane.
import { PAUSE, SHOWN, groupTitle, nameSegs, providerOf, shortAge, stateOf } from "./agents.js";
import { age, blank, groupedDigits, plural, seg, tokens } from "./cells.js";
import { cardTitle } from "./cards.js";

/** @typedef {import("./cells.js").Seg} Seg */
/** @typedef {import("./wire.js").Agent} Agent */
/** @typedef {import("./wire.js").EndedSession} EndedSession */
/** @typedef {import("./agents.js").Shown} Shown */
/** @typedef {import("./agents.js").Table} Table */
/** @typedef {{ shown: Shown, from: number, to: number }} Stretch */

const HOUR_MS = 60 * 60 * 1000;
/** The cells of each strip, the longest first. */
export const STRIPS = { long: 100, full: 60, short: 20 };

/** Each state in the order the legend names them. @type {readonly Shown[]} */
const STATES = ["working", "waiting", "shell", "failed", "idle", "suspended", "quiet", "unknown"];
/** Marks that fill a strip's cells: work is a bar, and an idle time the ground it stands on. @param {Shown} shown */
const markOf = (shown) => (shown === "working" ? "▆" : shown === "idle" ? "▁" : shown === "suspended" ? "║" : SHOWN[shown].glyph);

/**
 * The states of the hour before `end` in a `timeline` that lasts until `last`,
 * each since `since` and up to the activity `next`, which the last one has
 * none of.
 * @param {Agent["timeline"]} timeline @param {number} end @param {number} [last]
 */
export function stretchesOf(timeline, end, last = end) {
  const hour = [];
  for (const [index, { activity, since_ms: since, waiting_for: waitingFor }] of timeline.entries()) {
    const next = timeline[index + 1];
    const from = Math.max(since, end - HOUR_MS);
    const to = Math.min(next?.since_ms ?? last, last);
    if (from < to || (next === undefined && from === to)) {
      hour.push({ shown: stateOf(activity), since, from, to, waitingFor, next: next?.activity ?? null });
    }
  }
  return hour;
}

/**
 * The states of an agent's hour before `end`. One that the table shows quiet
 * is so from its last sign of life on.
 * @param {Agent} agent
 * @param {Shown | undefined} now What the table shows.
 * @param {number} end
 * @returns {Stretch[]}
 */
function hourOf(agent, now, end) {
  /** @type {Stretch[]} */
  const hour = stretchesOf(agent.timeline, end);
  const last = hour.at(-1);
  if (last !== undefined && now === "quiet") {
    const silent = Math.min(Math.max(agent.last_activity_ms ?? last.from, last.from), last.to);
    hour.splice(-1, 1, { ...last, to: silent }, { shown: "quiet", from: silent, to: last.to });
  }
  // A pause that began with this pass has no length yet.
  return hour.filter(({ shown, from, to }) => from < to || PAUSE[shown] !== undefined);
}

/** @param {readonly Stretch[]} hour @param {Shown} shown */
const timeIn = (hour, shown) => hour.reduce((ms, stretch) => (stretch.shown === shown ? ms + (stretch.to - stretch.from) : ms), 0);

/** A time of up to an hour, to the second. @param {number} ms */
export function lasted(ms) {
  const s = Math.floor(ms / 1000);
  if (s === 0 && ms > 0) return "<1s";
  return s > 60 && s < 3600 && s % 60 > 0 ? `${Math.floor(s / 60)}m${String(s % 60).padStart(2, "0")}s` : shortAge(ms);
}

/**
 * LAST HOUR in DETAILS: how long the row was in each state, how often it
 * waited for you, failed or was stopped, and the tokens it wrote.
 * @param {Table} table @param {number} index The row's index in the snapshot.
 * @returns {import("./details.js").Section}
 */
export function lastHour({ snapshot, shown: states }, index) {
  const agent = /** @type {Agent} */ (snapshot.agents[index]);
  const end = snapshot.captured_at_ms;
  const hour = hourOf(agent, states[index], end);
  const history = end - (hour[0]?.from ?? end);
  /** @type {import("./details.js").Field[]} */
  const fields = [];
  if (hour.length === 0) fields.push(["history", "none yet", "shade"]);
  else if (history < HOUR_MS) fields.push(["history", `${lasted(history)} of 1h`, "subtle"]);
  for (const shown of STATES) {
    const times = hour.filter((stretch) => stretch.shown === shown).map(({ from, to }) => to - from);
    const last = times.at(-1);
    if (last === undefined) continue;
    let value = lasted(times.reduce((sum, ms) => sum + ms));
    const pause = PAUSE[shown];
    if (pause !== undefined) {
      const many = times.length > 1;
      // The field's label says "failed" already.
      if (many) value += ` · ${times.length} ${pause[1].replace("failed ", "")} · max ${lasted(Math.max(...times))}`;
      if (states[index] === shown) value += many ? ` · open ${lasted(last)}` : " · open";
    }
    fields.push([shown === "working" ? "worked" : shown === "waiting" ? "waited" : SHOWN[shown].label, value, SHOWN[shown].role]);
  }
  const { output_last_hour: wrote, output_counted_since_ms: since } = agent.usage;
  if (wrote === null) fields.push(["wrote", "—", "shade"]);
  else {
    const counted = since === null ? "" : ` in ${lasted(Math.min(Math.max(end - since, 0), HOUR_MS))}`;
    fields.push(["wrote", `${groupedDigits(String(wrote))} ${wrote === 1 ? "token" : "tokens"}${counted} · with any subagents`, "text"]);
  }
  return { title: "LAST HOUR", fields };
}

/**
 * The state that took most of each of `cells` equal parts of the hour before
 * `end`, and null where TTAM knows of nothing.
 * @param {readonly Stretch[]} hour @param {number} end @param {number} cells
 */
function stripOf(hour, end, cells) {
  const start = end - HOUR_MS;
  const part = HOUR_MS / cells;
  /** @type {(Shown | null)[]} */
  const strip = Array(cells).fill(null);
  const most = new Uint32Array(cells);
  const spent = new Uint32Array(cells);
  // Add separate visits to the same state. A tie goes to the later state
  // in the legend, just as in the terminal.
  for (const state of STATES) {
    spent.fill(0);
    for (const { shown, from, to } of hour) {
      if (shown !== state) continue;
      for (let at = from; at < to; ) {
        const cell = Math.floor((at - start) / part);
        const until = Math.min(to, start + (cell + 1) * part);
        const ms = (spent[cell] ?? 0) + (until - at);
        spent[cell] = ms;
        if (ms >= (most[cell] ?? 0)) {
          most[cell] = ms;
          strip[cell] = state;
        }
        at = until;
      }
    }
  }
  return strip;
}

/** A strip's cells as segments, one for each run of a state. @param {readonly (Shown | null)[]} strip */
function marks(strip) {
  /** @type {Seg[]} */
  const segs = [];
  for (let at = 0; at < strip.length; ) {
    const shown = strip[at] ?? null;
    let end = at + 1;
    while (end < strip.length && (strip[end] ?? null) === shown) end += 1;
    segs.push(shown === null ? blank(" ".repeat(end - at)) : seg(markOf(shown).repeat(end - at), SHOWN[shown].role, "drawn"));
    at = end;
  }
  return segs;
}

/** A positive duration in the table or its spoken description. @param {number} ms */
const duration = (ms, fraction = "<1s") => (ms < 1000 ? fraction : ms < HOUR_MS ? lasted(ms) : age(ms));

/** A time in WORKED or WAITED. None at all beside a state not known is no zero. @param {number} ms @param {boolean} unknown @param {string} role */
const timeSeg = (ms, unknown, role) => (ms === 0 ? seg(unknown ? "?" : "0", "shade") : seg(duration(ms), role));

/** Output tokens in WROTE, which are unknown where nothing counts them. @param {number | null} wrote */
const wroteSeg = (wrote) => (wrote === null ? seg("—", "shade") : wrote === 0 ? seg("0", "shade") : seg(tokens(wrote), "text"));

/**
 * What sessions did in the hour. What each wrote has its subagents' part.
 * @typedef {{ worked: number, waited: number, unsure: boolean, wrote: number | null, counted: number }} Together `counted`: how long ago the first of those tokens could count, in ms.
 */

/** @returns {Together} */
export const together = () => ({ worked: 0, waited: 0, unsure: false, wrote: null, counted: 0 });

/** What a session wrote in the hour. @typedef {Pick<EndedSession, "output_last_hour" | "output_counted_since_ms">} Output */

/** @param {Together} sum @param {Output} output @param {number} end */
export function addTokens(sum, { output_last_hour: wrote, output_counted_since_ms: since }, end) {
  if (wrote === null) return;
  sum.wrote = (sum.wrote ?? 0) + wrote;
  sum.counted = Math.max(sum.counted, end - (since ?? end));
}

/** @param {readonly Together[]} sums @param {readonly Stretch[]} hour @param {Output} output @param {number} end */
function add(sums, hour, output, end) {
  const [worked, waited, unsure] = [timeIn(hour, "working"), timeIn(hour, "waiting"), timeIn(hour, "unknown") > 0];
  for (const sum of sums) {
    sum.worked += worked;
    sum.waited += waited;
    sum.unsure ||= unsure;
    addTokens(sum, output, end);
  }
}

/** Adds the hour of a session to each of `sums`, without its subagents' time. @param {readonly Together[]} sums @param {Table} table @param {number} index */
export function addHour(sums, { snapshot, shown }, index) {
  const agent = /** @type {Agent} */ (snapshot.agents[index]);
  const end = snapshot.captured_at_ms;
  add(sums, hourOf(agent, shown[index], end), agent.usage, end);
}

/** Adds a session that ended, until a pass last saw it. @param {readonly Together[]} sums @param {EndedSession} session @param {number} end */
export function addEnded(sums, session, end) {
  add(sums, stretchesOf(session.timeline, end, Math.min(session.last_seen_ms, end)), session, end);
}

/** How much of the hour the tokens are counted in, if not all. @param {Together} sum */
export const countedIn = (sum) => (sum.wrote !== null && sum.counted < HOUR_MS ? age(sum.counted) : null);

/** WORKED, WAITED and WROTE. @param {Together} sum */
export const totalsOf = (sum) => ({
  worked: timeSeg(sum.worked, sum.unsure, "green"),
  waited: timeSeg(sum.waited, sum.unsure, "yellow"),
  wrote: wroteSeg(sum.wrote),
});

/** A group's line before one of its sessions counts. */
const NOTHING_YET = { worked: blank(""), waited: blank(""), wrote: blank("") };

/** How many minutes ago each quarter or half of a strip begins, and `now` at its end. @param {number} cells */
export function axis(cells) {
  const labels = cells >= 40 ? ["60m", "45m", "30m", "15m"] : ["60m", "30m"];
  return `${labels.map((label) => label.padEnd(cells / labels.length)).join("").slice(0, cells - 3)}now`;
}

/**
 * @typedef {object} Line
 * @property {string} key
 * @property {string | null} row_id The row of AGENTS it leads to. Null on a group's line and on a parent that only shows where a match belongs.
 * @property {Seg[]} name
 * @property {{ long: Seg[], full: Seg[], short: Seg[], spoken: string } | null} strip Null on a group's line.
 * @property {Seg} worked
 * @property {Seg} waited
 * @property {Seg} wrote With what its subagents wrote.
 */

/**
 * Elapsed time and peak per minute of the hour, oldest first. Known transitions
 * leave before other sessions start. A last sighting counts at that instant.
 * @param {readonly {from: number, to: number, last?: boolean}[]} intervals
 * @param {number} end
 */
export function concurrent(intervals, end) {
  const changes = [];
  for (const { from, to, last = false } of intervals) {
    changes.push({ at: from, start: true, last: false }, { at: Math.min(to, end), start: false, last });
  }
  changes.sort((a, b) => a.at - b.at || Number(a.last) - Number(b.last) || Number(a.start) - Number(b.start));
  /** @type {number[]} */
  const minutes = Array(60).fill(0);
  const minute = (/** @type {number} */ at) => Math.min(59, 60 - Math.ceil((end - at) / 60_000));
  let [any, together, active, before] = [0, 0, 0, 0];
  for (const { at, start, last } of changes) {
    if (active > 0 && at > before) {
      any += at - before;
      if (active > 1) together += at - before;
      const first = minute(before);
      const after = 60 - Math.floor((end - at) / 60_000);
      for (let i = first; i < after; i++) minutes[i] = Math.max(minutes[i] ?? 0, active);
    }
    if (last) {
      const i = minute(at);
      minutes[i] = Math.max(minutes[i] ?? 0, active);
    }
    active += start ? 1 : -1;
    before = at;
  }
  return { any, together, minutes };
}

/**
 * TIMELINE of the rows of AGENTS, or null while there is none. A pane that
 * shows only its title has no lines.
 * @param {Table} table @param {boolean} [open]
 */
export function timelinePane(table, open = true) {
  const title = cardTitle("TIMELINE", `the last hour${table.filtered ? " · filtered" : ""}`);
  if (table.snapshot.agents.length === 0) return null;
  if (!open) return { title, lines: [], total: [], legend: [], work: null };
  // What a pass read holds for that pass, however old it is by now.
  const end = table.snapshot.captured_at_ms;
  let sessions = 0;
  /** @type {Stretch[]} */
  const working = [];
  const all = together();
  /** What the sessions of the group whose lines are read did. */
  let group = together();
  /** @type {Line | undefined} */
  let groupLine;
  /** @type {Set<Shown | null>} */
  const seen = new Set();
  /** @type {Line[]} */
  const lines = [];
  for (const line of table.lines) {
    if (line.kind === "host") continue;
    if (line.kind === "group") {
      group = together();
      lines.push({ key: `group ${line.home}`, row_id: null, name: groupTitle(providerOf(table.providers, line.provider), line.profile), strip: null, ...NOTHING_YET });
      groupLine = lines.at(-1);
      continue;
    }
    const agent = /** @type {Agent} */ (table.snapshot.agents[line.row.index]);
    const hour = hourOf(agent, table.shown[line.row.index], end);
    const [work, wait] = [timeIn(hour, "working"), timeIn(hour, "waiting")];
    const unknown = timeIn(hour, "unknown") > 0;
    if (line.row.depth === 0 && !table.parentsOnly.has(line.row.index)) {
      sessions += 1;
      for (const stretch of hour) if (stretch.shown === "working") working.push(stretch);
      add([all, group], hour, agent.usage, end);
      if (groupLine !== undefined) Object.assign(groupLine, totalsOf(group));
    }
    const [long, full, short] = [STRIPS.long, STRIPS.full, STRIPS.short].map((cells) => stripOf(hour, end, cells));
    // Which of the three shows is for app.css to say.
    for (const shown of [long, full, short].flatMap((strip) => strip ?? [])) seen.add(shown);
    const spoken = STATES.map((shown) => ({ shown, ms: timeIn(hour, shown) })).filter(({ ms }) => ms > 0);
    lines.push({
      key: `agent ${agent.row_id}`,
      row_id: table.parentsOnly.has(line.row.index) ? null : agent.row_id,
      name: nameSegs(table, line.row),
      strip: {
        long: marks(long ?? []),
        full: marks(full ?? []),
        short: marks(short ?? []),
        spoken: spoken.map(({ shown, ms }) => `${SHOWN[shown].label} ${duration(ms, "less than one second")}`).join(", "),
      },
      worked: timeSeg(work, unknown, "green"),
      waited: timeSeg(wait, unknown, "yellow"),
      wrote: wroteSeg(agent.usage.output_last_hour),
    });
  }
  /** @type {Seg[][]} */
  const legend = STATES.filter((shown) => seen.has(shown)).map((shown) => [seg(markOf(shown), SHOWN[shown].role, "drawn"), seg(` ${SHOWN[shown].label}`, "dim")]);
  if (seen.has(null)) legend.push([seg("blank: no history", "dim")]);
  const measured = sessions > 1 ? concurrent(working, end) : null;
  const work = measured && measured.together > 0
    ? { any: lasted(measured.any), together: lasted(measured.together), minutes: measured.minutes }
    : null;
  if (work) {
    legend.unshift(
      [seg("1+ working ", "dim"), seg(work.any, "green")],
      [seg("2+ at once ", "dim"), seg(work.together, "green")],
      [seg("peak ", "dim"), seg(String(Math.max(...work.minutes)), "green", "bold")],
    );
  }
  const { worked, waited, wrote } = totalsOf(all);
  const counted = countedIn(all);
  return {
    title,
    lines,
    total: sessions === 0 ? [] : [
      [seg(plural(sessions, "session", "sessions"), "subtle")],
      [worked],
      [waited],
      // In how much of the hour, if not all, on a line of its own.
      [wrote, ...(counted === null ? [] : [seg(`\nin ${counted}`, "dim")])],
    ],
    legend,
    work,
  };
}
