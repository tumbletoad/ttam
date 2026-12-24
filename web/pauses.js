// PAUSES as the terminal writes it (crates/ttam/src/ui/pauses.rs): each time
// in the last hour that a row of AGENTS waited for you or was stopped, the
// longest first, and how long anyone waited. app.css says which columns a
// narrow pane leaves out.
import { SHOWN, projectOf, providerOf, providerRole, shortAge, shownOf, stateOf } from "./agents.js";
import { cardTitle } from "./cards.js";
import { clean, plural, seg, trim } from "./cells.js";
import { lasted, stretchesOf } from "./timeline.js";

/** @typedef {import("./cells.js").Seg} Seg */
/** @typedef {import("./wire.js").Agent} Agent */
/** @typedef {import("./agents.js").Table} Table */
/** @typedef {{ index: number, waits: boolean, from: number, to: number, gap: boolean, key: string }} Pause `gap` where a time that TTAM could not read ended it. */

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

/** Every pause of the table's rows in the hour before `end`, the longest first and then the last to end. @param {Table} table @param {number} end @param {boolean} demo */
function pausesOf(table, end, demo) {
  /** @type {Pause[]} */
  const pauses = [];
  for (const line of table.lines) {
    if (line.kind !== "agent") continue;
    const { index } = line.row;
    if (table.parentsOnly.has(index)) continue;
    const agent = /** @type {Agent} */ (table.snapshot.agents[index]);
    for (const { shown, since, from, to, next } of stretchesOf(agent.timeline, end)) {
      if (shown !== "waiting" && shown !== "suspended") continue;
      // The demo makes each time anew at the same age on each pass.
      const key = `${agent.row_id} ${demo ? end - since : since}`;
      // One that is still open ends after all others.
      pauses.push({ index, waits: shown === "waiting", from, to: next === null ? Infinity : to, gap: next !== null && stateOf(next) === "unknown", key });
    }
  }
  const ms = (/** @type {Pause} */ { from, to }) => Math.min(to, end) - from;
  return pauses.sort((a, b) => ms(b) - ms(a) || (a.to === b.to ? 0 : b.to - a.to) || Number(a.gap) - Number(b.gap) || a.index - b.index);
}

/** Elapsed waiting and the most sessions waiting at once in each minute, oldest first. @param {readonly Pause[]} pauses @param {number} end */
function waitedOf(pauses, end) {
  const waits = pauses.filter(({ waits }) => waits);
  const changes = waits.flatMap(({ from, to }) => [{ at: from, by: 1 }, { at: Math.min(to, end), by: -1 }]).sort((a, b) => a.at - b.at);
  /** @type {number[]} */
  const minutes = Array(60).fill(0);
  // A wait that starts at the scan counts now but adds no time.
  minutes[59] = waits.filter(({ to }) => to === Infinity).length;
  let [any, together, active, before] = [0, 0, 0, 0];
  for (const { at, by } of changes) {
    if (active > 0 && at > before) {
      any += at - before;
      if (active > 1) together += at - before;
      // Only a positive overlap counts, even within the same minute.
      const first = 60 - Math.ceil((end - before) / 60_000);
      const after = 60 - Math.floor((end - at) / 60_000);
      for (let i = first; i < after; i++) minutes[i] = Math.max(minutes[i] ?? 0, active);
    }
    active += by;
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
 * PAUSES of the rows of AGENTS, or null while there is none. `head` sums them
 * up, also while the list is closed and has no rows. It is a line that wraps,
 * so it has what the terminal's title adds.
 * @param {Table} table
 * @param {{ home: string | null, quiet_after_ms: number, demo: boolean }} setup
 * @param {boolean} [open]
 * @returns {{ title: Seg[], head: Seg[], minutes: number[] | null, rows: { key: string, row_id: string, cells: Seg[][], own?: import("./agents.js").Own | undefined }[] } | null}
 */
export function pausesPane(table, setup, open = true) {
  const { snapshot } = table;
  if (snapshot.agents.length === 0) return null;
  // What a pass read holds for that pass, however old it is by now.
  const end = snapshot.captured_at_ms;
  const pauses = pausesOf(table, end, setup.demo);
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
    const agent = /** @type {Agent} */ (snapshot.agents[pause.index]);
    const { glyph, label, role } = SHOWN[pause.waits ? "waiting" : "suspended"];
    const now = SHOWN[shownOf(agent, end, setup.quiet_after_ms)];
    const { segs: project, own } = agent.project === null ? { segs: [seg("—", "soft")] } : projectOf(table, agent, agent.project, setup.home);
    const cells = {
      time: [seg(lasted(Math.min(pause.to, end) - pause.from), role, "bold")],
      kind: [seg(glyph, role, "drawn"), seg(` ${label}`, role)],
      end: [endSeg(pause, end)],
      agent: [seg(`${table.isRoot[pause.index] ? "" : "↳ "}${clean(trim(agent.name))}`, "text")],
      now: [seg(now.label, now.role)],
      app: [seg(providerOf(table.providers, agent.provider).label, providerRole(agent.provider))],
      host: [seg(String(agent.owner.pid), "subtle")],
      project,
    };
    return { key: pause.key, row_id: agent.row_id, cells: COLUMNS.map(({ id }) => cells[id]), own };
  });
  return { ...summary, rows };
}
