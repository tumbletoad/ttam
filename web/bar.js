// The top bar as the terminal view writes it where nothing is cut
// (crates/ttam/src/ui/summary.rs): the mark and the title, the counts, the machine's CPU, memory and
// load, then the host and the clock, or how stale the snapshot is, or what
// the collector's pass waits for while it stands still. app.css wraps it and
// leaves items out on a narrow page.
import { age, blank, bytes, clean, clock, cpuText, f32, fixed, seg, trim, truncate } from "./cells.js";
import { countsOf } from "./agents.js";

/** @typedef {import("./cells.js").Seg} Seg */
/** @typedef {import("./agents.js").Table} Table */
/** @typedef {import("./wire.js").Waiting} Waiting */

/**
 * What the pass waits for at `atMs`, as the terminal says it.
 * @param {Waiting} waiting
 * @param {number} atMs
 */
export function waitingText(waiting, atMs) {
  return `waiting ${Math.floor(Math.max(atMs - waiting.since_ms, 0) / 1000)} s for ${clean(waiting.subject)}`;
}

/**
 * One item of the bar: a dim label and its value, or a mark.
 * @typedef {{ key: string, segs: Seg[] }} Item
 */

/**
 * The bar's items, left and right.
 * @param {Table} table
 * @param {{ stale_after_ms: number }} setup
 * @param {number} atMs
 * @param {(ms: number) => number} offsetMinutes
 * @param {Waiting | null} [waiting] What the pass waits for while it stands still.
 * @returns {{ left: Item[], right: Item[] }}
 */
export function topBar(table, setup, atMs, offsetMinutes, waiting = null) {
  const { snapshot } = table;
  const collecting = snapshot.generation === 0;
  const c = countsOf(table);
  /** @type {Item[]} */
  const left = [{ key: "title", segs: [seg("◆", "accent", "drawn"), blank(" "), seg("Agent Monitor", "bright", "bold")] }];
  /** @param {string} key @param {Seg} value */
  const stat = (key, value) => left.push({ key, segs: [seg(`${key} `, "dim"), value] });
  if (!collecting) {
    stat("agents", seg(String(c.agents), "bright", "bold"));
    stat("working", c.working > 0 ? seg(String(c.working), "green", "bold") : seg(String(c.working), "bright"));
    if (c.waiting > 0) stat("waiting", seg(String(c.waiting), "yellow", "bold"));
    if (c.shell > 0) stat("shell", seg(String(c.shell), "accent"));
    if (c.failed > 0) stat("failed", seg(String(c.failed), "red", "bold"));
    stat("idle", seg(String(c.idle), "bright"));
    if (c.suspended > 0) stat("suspended", seg(String(c.suspended), "purple"));
    if (c.quiet > 0) stat("quiet", seg(String(c.quiet), "orange"));
    if (c.unknown > 0) stat("unknown", seg(String(c.unknown), "subtle"));
    stat("subagents", seg(String(c.subagents), "bright"));
  }
  const machine = snapshot.resources.length > 0 || snapshot.load_average !== null;
  if (machine && !collecting) left.push({ key: "rule", segs: [seg("│", "track", "drawn")] });
  if (snapshot.resources.length > 0) {
    // Unknown while any process has no rate: a sum without it would read as the whole.
    let cpu = /** @type {number | null} */ (0);
    for (const r of snapshot.resources) cpu = cpu === null || r.cpu_percent === null ? null : f32(cpu + Math.max(f32(r.cpu_percent), 0));
    stat("cpu", seg(cpuText(cpu), cpu === null ? "shade" : "text"));
    stat("mem", seg(bytes(snapshot.resources.reduce((sum, r) => sum + r.rss_bytes, 0)), "text"));
  }
  if (snapshot.load_average !== null) stat("load", seg(snapshot.load_average.map((load) => fixed(load, 2)).join(" "), "text"));
  /** @type {Item[]} */
  const right = [];
  const host = truncate(clean(trim(snapshot.host)), 30);
  if (host !== "") right.push({ key: "host", segs: [seg(host, "dim")] });
  right.push({ key: "status", segs: status() });
  return { left, right };

  /** @returns {Seg[]} */
  function status() {
    if (waiting !== null) return [seg(`◌ ${waitingText(waiting, atMs)}`, "yellow", "bold", "sign:◌")];
    if (collecting) return [seg("◌ collecting…", "dim", "sign:◌")];
    if (atMs - snapshot.captured_at_ms > setup.stale_after_ms) return [seg(`● stale ${age(atMs - snapshot.captured_at_ms)}`, "red", "bold", "sign:●")];
    return [seg("●", "green", "drawn"), seg(` ${clock(atMs, offsetMinutes)}`, "bright", "bold")];
  }
}
