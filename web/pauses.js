// PAUSES as the terminal writes it (crates/ttam/src/ui/pauses.rs): each
// wait, error or suspension in the last hour, including sessions that ended.
import { PAUSE, SHOWN, projectOf, providerOf, providerRole, requestLabel, shortAge, shownOf, stateLabel, stateOf } from "./agents.js";
import { cardTitle } from "./cards.js";
import { clean, plural, seg, shortPath, trim } from "./cells.js";
import { concurrent, lasted, stretchesOf } from "./timeline.js";

/** @typedef {import("./cells.js").Seg} Seg */
/** @typedef {import("./wire.js").Agent} Agent */
/** @typedef {import("./agents.js").Table} Table */
/** @typedef {Agent | import("./wire.js").EndedSession} Session */
/** @typedef {{ from: number, to: number, last: boolean }} Interval */
/** @typedef {Interval & { session: Session, index: number, shown: import("./agents.js").Shown, waitingFor: Agent["waiting_for"], gap: boolean, since: number, duration: number }} Pause */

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

/** Pauses in the hour before `end`. @param {Table} table @param {number} end @param {boolean} open */
function pausesOf(table, end, open) {
  // The closed list still shows counts, gaps and time spent waiting.
  /** @type {Pause[]} */
  const pauses = [];
  /** @type {Record<string, number>} */
  const byKind = {};
  /** @type {Interval[]} */
  const waits = [];
  let hasGap = false;
  /** @param {Session} session @param {number} index */
  function add(session, index) {
    const live = "owner" in session;
    const through = live ? end : Math.min(session.last_seen_ms, end);
    for (const { shown, since, from, to, waitingFor, next } of stretchesOf(session.timeline, end, through)) {
      if (PAUSE[shown] === undefined) continue;
      const last = next === null;
      const gap = last ? !live : stateOf(next) === "unknown";
      byKind[shown] = (byKind[shown] ?? 0) + 1;
      hasGap ||= gap;
      const pause = open
        ? { session, index, shown, waitingFor, from, to: live && last ? Infinity : to, last, gap, since, duration: to - from }
        : null;
      if (pause) pauses.push(pause);
      if (shown === "waiting") waits.push(pause ?? { from, to, last });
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
  return { pauses, byKind, waits, hasGap };
}

/** When a pause ended. @param {Pause} pause @param {number} end @returns {Seg} */
function endSeg({ shown, to, gap }, end) {
  if (to === Infinity) return seg("open", SHOWN[shown].role, "bold");
  const ago = end - to;
  const when = ago > 0 && ago < 1000 ? "<1s" : shortAge(ago);
  return gap ? seg(`${when}?`, "dim") : seg(`${when} ago`, "subtle");
}

/** @param {Agent | null} agent @param {number} end @param {number} quietAfter */
function atScan(agent, end, quietAfter) {
  if (agent === null) return seg("ended", "dim");
  const shown = shownOf(agent, end, quietAfter);
  return seg(stateLabel(shown, agent), SHOWN[shown].role);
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
  const { pauses, byKind, waits, hasGap } = pausesOf(table, end, open);
  const counts = Object.entries(PAUSE).flatMap(([kind, [one, many]]) => {
    const n = byKind[kind] ?? 0;
    return n > 0 ? [plural(n, one, many)] : [];
  });
  if (snapshot.agents.length === 0 && counts.length === 0) return null;
  const title = cardTitle("PAUSES", `the last hour${table.filtered ? " · filtered" : ""}`);
  if (counts.length === 0) return { title, head: [seg("No pauses recorded", "dim")], minutes: null, rows: [] };
  const { any, together, minutes } = concurrent(waits, end);
  const head = waits.length === 0 ? [] : [
    seg("any session waiting ", "dim"), seg(lasted(any), "yellow"),
    seg(" · two or more at once ", "dim"), seg(lasted(together), "yellow"),
    seg(" · peak ", "dim"), seg(String(Math.max(...minutes)), "yellow", "bold"), seg(" · ", "dim"),
  ];
  head.push(seg(counts.join(", "), "subtle"));
  if (hasGap) head.push(seg(" · ? gap", "dim"));
  const summary = { title, head, minutes: waits.length > 0 ? minutes : null };
  if (!open) return { ...summary, rows: [] };
  // Only the open list needs the longest first, then the latest to end.
  pauses.sort((a, b) => b.duration - a.duration || (a.to === b.to ? 0 : b.to - a.to) || Number(a.gap) - Number(b.gap) || a.index - b.index);
  const rows = pauses.map((pause) => {
    const { session } = pause;
    const agent = "owner" in session ? session : null;
    const { glyph, label, role } = SHOWN[pause.shown];
    const kind = pause.shown === "waiting" ? requestLabel(pause.waitingFor) ?? label : label;
    const { segs: project, own } = session.project !== null && agent !== null
      ? projectOf(table, agent, session.project, setup.home)
      : { segs: [seg(session.project === null ? "—" : shortPath(session.project, setup.home), "soft")] };
    const place = agent === null ? [seg("▼ ", "text", "drawn")] : table.isRoot[pause.index] ? [] : [seg("↳ ", "text", "as:subagent")];
    const cells = {
      time: [seg(lasted(pause.duration), role, "bold")],
      kind: [seg(glyph, role, "drawn"), seg(` ${kind}`, role)],
      end: [endSeg(pause, end)],
      agent: [...place, seg(clean(trim(session.name)), "text")],
      now: [atScan(agent, end, setup.quiet_after_ms)],
      app: [seg(providerOf(table.providers, session.provider).label, providerRole(session.provider))],
      host: [agent === null ? seg("—", "soft") : seg(String(agent.owner.pid), "subtle")],
      project,
    };
    // The demo makes each time anew at the same age on each pass.
    const key = `${session.row_id} ${setup.demo ? end - pause.since : pause.since}`;
    return { key, row_id: agent?.row_id ?? null, cells: COLUMNS.map(({ id }) => cells[id]), own };
  });
  return { ...summary, rows };
}
