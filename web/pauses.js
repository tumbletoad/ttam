// PAUSES as the terminal writes it (crates/ttam/src/ui/pauses.rs): each
// wait or suspension in the last hour, including sessions that ended.
import { SHOWN, projectOf, providerOf, providerRole, shortAge, shownOf, stateOf } from "./agents.js";
import { cardTitle } from "./cards.js";
import { clean, plural, seg, shortPath, trim } from "./cells.js";
import { lasted, stretchesOf } from "./timeline.js";

/** @typedef {import("./cells.js").Seg} Seg */
/** @typedef {import("./wire.js").Agent} Agent */
/** @typedef {import("./agents.js").Table} Table */
/** @typedef {Agent | import("./wire.js").EndedSession} Session */
/** @typedef {{ session: Session, index: number, waits: boolean, from: number, to: number, last: boolean, gap: boolean, key: string }} Pause */

/** The columns of the list, from left to right. */
export const COLUMNS = /** @type {const} */ ([
  { id: "time", label: "TIME↓", align: "right" },
  { id: "kind", label: "PAUSE", align: "left" },
  { id: "end", label: "END", align: "right" },
  { id: "agent", label: "AGENT", align: "left" },
  { id: "now", label: "AT SCAN", align: "left" },
  { id: "app", label: "APP", align: "left" },
  { id: "host", label: "HOST PID", align: "right" },
  { id: "project", label: "PROJECT", align: "left" },
]);

/** Pauses in the hour before `end`, longest first and then latest to end. @param {Table} table @param {number} end @param {boolean} demo */
function pausesOf(table, end, demo) {
  /** @type {Pause[]} */
  const pauses = [];
  /** @param {Session} session @param {number} index */
  function add(session, index) {
    const live = "owner" in session;
    const through = live ? end : Math.min(session.last_seen_ms, end);
    for (const { shown, since, from, to, next } of stretchesOf(session.timeline, end, through)) {
      if (shown !== "waiting" && shown !== "suspended") continue;
      // The demo makes each time anew at the same age on each pass.
      const key = `${session.row_id} ${demo ? end - since : since}`;
      const last = next === null;
      const gap = next === null ? !live : stateOf(next) === "unknown";
      pauses.push({ session, index, waits: shown === "waiting", from, to: live && last ? Infinity : to, last, gap, key });
    }
  }
  for (const line of table.lines) {
    if (line.kind !== "agent" || table.parentsOnly.has(line.row.index)) continue;
    add(/** @type {Agent} */ (table.snapshot.agents[line.row.index]), line.row.index);
  }
  table.snapshot.ended_sessions.forEach((session, index) => {
    if (table.filtered) {
      const provider = providerOf(table.providers, session.provider).label;
      const labels = [session.name, provider, session.project, session.worktree_of, "▼ ended"].join(" ").toLowerCase();
      if (!table.words.every((word) => labels.includes(word))) return;
    }
    add(session, table.snapshot.agents.length + index);
  });
  const ms = (/** @type {Pause} */ { from, to }) => Math.min(to, end) - from;
  return pauses.sort((a, b) => ms(b) - ms(a) || (a.to === b.to ? 0 : b.to - a.to) || Number(a.gap) - Number(b.gap) || a.index - b.index);
}

/** Elapsed waiting and the most sessions waiting at once in each minute, oldest first. @param {readonly Pause[]} pauses @param {number} end */
function waitedOf(pauses, end) {
  const waits = pauses.filter(({ waits }) => waits);
  // A known transition leaves before the next wait starts. A session still
  // waiting at its last scan counts at that instant without adding any time.
  const changes = waits.flatMap(({ from, to, last }) => [
    { at: from, start: true, last: false },
    { at: Math.min(to, end), start: false, last },
  ]).sort((a, b) => a.at - b.at || Number(a.last) - Number(b.last) || Number(a.start) - Number(b.start));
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

/** When a pause ended. @param {Pause} pause @param {number} end @returns {Seg} */
function endSeg({ waits, to, gap }, end) {
  if (to === Infinity) return seg("open", SHOWN[waits ? "waiting" : "suspended"].role, "bold");
  const ago = end - to;
  const when = ago > 0 && ago < 1000 ? "<1s" : shortAge(ago);
  return gap ? seg(`${when}?`, "dim") : seg(`${when} ago`, "subtle");
}

/**
 * PAUSES of the current and ended sessions. `head` sums them
 * up, also while the list is closed and has no rows. It is a line that wraps,
 * so it has what the terminal's title adds.
 * @param {Table} table
 * @param {{ home: string | null, quiet_after_ms: number, demo: boolean }} setup
 * @param {boolean} [open]
 * @returns {{ title: Seg[], head: Seg[], minutes: number[] | null, rows: { key: string, row_id: string | null, cells: Seg[][], own?: import("./agents.js").Own | undefined }[] } | null}
 */
export function pausesPane(table, setup, open = true) {
  const { snapshot } = table;
  // What a pass read holds for that pass, however old it is by now.
  const end = snapshot.captured_at_ms;
  const pauses = pausesOf(table, end, setup.demo);
  if (snapshot.agents.length === 0 && pauses.length === 0) return null;
  const title = cardTitle("PAUSES", `the last hour${table.filtered ? " · filtered" : ""}`);
  if (pauses.length === 0) return { title, head: [seg("No pauses recorded", "dim")], minutes: null, rows: [] };
  const waits = pauses.filter(({ waits }) => waits).length;
  const stops = pauses.length - waits;
  const counts = [waits > 0 ? plural(waits, "wait", "waits") : "", stops > 0 ? plural(stops, "stop", "stops") : ""].filter((count) => count !== "");
  const { any, together, minutes } = waitedOf(pauses, end);
  const head = waits === 0 ? [] : [
    seg("any session waiting ", "dim"), seg(lasted(any), "yellow"),
    seg(" · two or more at once ", "dim"), seg(lasted(together), "yellow"),
    seg(" · peak ", "dim"), seg(String(Math.max(...minutes)), "yellow", "bold"), seg(" · ", "dim"),
  ];
  head.push(seg(counts.join(", "), "subtle"));
  if (pauses.some(({ gap }) => gap)) head.push(seg(" · ? gap", "dim"));
  const summary = { title, head, minutes: waits > 0 ? minutes : null };
  if (!open) return { ...summary, rows: [] };
  const rows = pauses.map((pause) => {
    const { session } = pause;
    const agent = "owner" in session ? session : null;
    const { glyph, label, role } = SHOWN[pause.waits ? "waiting" : "suspended"];
    const now = agent === null ? null : SHOWN[shownOf(agent, end, setup.quiet_after_ms)];
    const { segs: project, own } = session.project !== null && agent !== null
      ? projectOf(table, agent, session.project, setup.home)
      : { segs: [seg(session.project === null ? "—" : shortPath(session.project, setup.home), "soft")] };
    const prefix = agent === null ? "▼ " : table.isRoot[pause.index] ? "" : "↳ ";
    const cells = {
      time: [seg(lasted(Math.min(pause.to, end) - pause.from), role, "bold")],
      kind: [seg(glyph, role, "drawn"), seg(` ${label}`, role)],
      end: [endSeg(pause, end)],
      agent: [seg(`${prefix}${clean(trim(session.name))}`, "text")],
      now: [now === null ? seg("ended", "dim") : seg(now.label, now.role)],
      app: [seg(providerOf(table.providers, session.provider).label, providerRole(session.provider))],
      host: [agent === null ? seg("—", "soft") : seg(String(agent.owner.pid), "subtle")],
      project,
    };
    return { key: pause.key, row_id: agent?.row_id ?? null, cells: COLUMNS.map(({ id }) => cells[id]), own };
  });
  return { ...summary, rows };
}
