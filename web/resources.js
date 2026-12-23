// RESOURCES as the terminal writes it (crates/ttam/src/ui/resources.rs): each
// host and helper, the one that uses the most CPU or memory first, and what
// they use together. app.css says which columns a narrow pane leaves out.
import { SHOWN, bars, byProcess, cpuRole, keyOf, meter, projectOf, providerOf, providerRole, shortAge } from "./agents.js";
import { cardTitle } from "./cards.js";
import { bytes, clean, cpuText, f32, plural, seg, surfaceText, wholePercent } from "./cells.js";

/** @typedef {import("./cells.js").Seg} Seg */
/** @typedef {import("./wire.js").Agent} Agent */
/** @typedef {import("./wire.js").ProcessKey} ProcessKey */
/** @typedef {import("./agents.js").Shown} Shown */
/** @typedef {import("./agents.js").Table} Table */
/** What the list is sorted by. @typedef {"cpu" | "mem"} Order */
/** @typedef {{ shown: Shown, lasted: number | null }} State `lasted` in ms, where that is known. */
/** @typedef {{ owner: ProcessKey, cpu: number | null, mem: number, state: State | null, history: readonly number[], provider: string | null, name: Seg[] }} Process */
/** @typedef {{ id: string, label: string, align: "left" | "right" }} Column */

/** Hosts whose agents have been idle for this long are added up in the head. */
const LONG_IDLE_MS = 3_600_000;
/** How many of the last readings RECENT CPU shows. */
const READINGS = 12;
/** From the least to the busiest, and then one that waits for you. @type {readonly Shown[]} */
const BUSY = ["idle", "suspended", "quiet", "unknown", "shell", "working", "waiting"];

/** The columns from left to right. SHARE follows the one it is of. @param {Order} order @returns {Column[]} */
export function columnsOf(order) {
  /** @param {string} id @param {string} label @returns {Column} */
  const right = (id, label) => ({ id, label, align: "right" });
  const share = right("share", order === "cpu" ? "CPU SHARE" : "MEM SHARE");
  const [cpu, mem] = [right("cpu", "CPU"), right("mem", "MEM")];
  return [
    ...(order === "cpu" ? [cpu, share, mem] : [cpu, mem, share]),
    right("recent", "RECENT CPU"),
    right("peak", "PEAK CPU"),
    right("pid", "PID"),
    { id: "agents", label: "AGENTS", align: "left" },
    { id: "app", label: "PROVIDER", align: "left" },
    { id: "name", label: "PROCESS", align: "left" },
  ];
}

/**
 * What two agents of one process do together: what the later one in BUSY does,
 * so they are idle only where each is, and since the last went idle.
 * @param {State} a
 * @param {State} b
 * @returns {State}
 */
function joined(a, b) {
  const by = BUSY.indexOf(a.shown) - BUSY.indexOf(b.shown);
  if (by !== 0) return by > 0 ? a : b;
  if (a.shown !== "idle") return { shown: a.shown, lasted: a.lasted === null ? b.lasted : Math.max(a.lasted, b.lasted ?? 0) };
  return { shown: "idle", lasted: a.lasted === null || b.lasted === null ? null : Math.min(a.lasted, b.lasted) };
}

/** Every host and then every helper, as the snapshot has them. @param {Table} table @param {string | null} home @param {number} atMs @returns {Process[]} */
function processesOf(table, home, atMs) {
  const { snapshot } = table;
  const at = Math.max(atMs, snapshot.captured_at_ms);
  /** @type {Map<string, { state: State, first: Agent }>} */
  const hosts = new Map();
  snapshot.agents.forEach((agent, index) => {
    // A session that was resumed can have gone idle before it started here.
    const since = agent.activity_since_ms === null ? null : Math.max(agent.activity_since_ms, agent.started_at_ms ?? 0);
    const state = { shown: /** @type {Shown} */ (table.shown[index]), lasted: since === null ? null : Math.max(at - since, 0) };
    const host = hosts.get(keyOf(agent.owner));
    if (host === undefined) hosts.set(keyOf(agent.owner), { state, first: agent });
    else host.state = joined(host.state, state);
  });
  return [
    ...snapshot.resources.map((r) => {
      const host = hosts.get(keyOf(r.owner));
      const threads = table.hostRoots.get(keyOf(r.owner)) ?? 0;
      return {
        owner: r.owner,
        cpu: r.cpu_percent === null ? null : f32(r.cpu_percent),
        mem: r.rss_bytes,
        state: host?.state ?? null,
        history: r.cpu_history.slice(-READINGS).map(f32),
        provider: host?.first.provider ?? null,
        name: host === undefined ? [seg("host", "dim")] : threads > 1 ? [seg(`${threads} threads · shared host`, "bright", "bold")] : sessionSegs(table, host.first, home),
      };
    }),
    ...snapshot.helpers.map((h) => ({
      owner: h.owner,
      cpu: h.cpu_percent === null ? null : f32(h.cpu_percent),
      mem: h.rss_bytes,
      state: null,
      history: [],
      provider: h.provider,
      name: [seg("helper · ", "subtle"), seg(clean(h.label), "text"), ...(h.detail === null ? [] : [seg(` · ${clean(h.detail)}`, "dim")])],
    })),
  ];
}

/** The one session of a host. @param {Table} table @param {Agent} agent @param {string | null} home @returns {Seg[]} */
function sessionSegs(table, agent, home) {
  const surface = surfaceText(agent.surface);
  /** @type {Seg[]} */
  const name = [seg(clean(agent.name), "bright")];
  if (surface !== null) name.push(seg(` · ${surface}`, "dim"));
  if (agent.project === null) return name;
  const [folder, ...branch] = projectOf(table, agent, agent.project, home).segs;
  return [...name, seg(" · ", "subtle"), seg(folder?.[0] ?? "", "subtle"), ...branch];
}

/** What the agents of a host do, and for how long where that has a time. @param {State | null} state @returns {Seg[]} */
function stateSegs(state) {
  if (state === null) return [];
  const { glyph, label, role } = SHOWN[state.shown];
  const age = state.lasted === null || state.shown === "quiet" || state.shown === "suspended" ? "" : shortAge(state.lasted);
  return [seg(glyph, role, "drawn"), seg(` ${label}${age.padStart(12 - label.length)}`, role)];
}

/** What the processes use together, and what the hosts hold whose agents have been idle for long. @param {Table} table @param {readonly Process[]} processes @returns {Seg[]} */
function sumsOf(table, processes) {
  const { resources, helpers } = table.snapshot;
  const [hosts, others] = [plural(resources.length, "host", "hosts"), plural(helpers.length, "helper", "helpers")];
  // A missing rate makes the total unknown.
  const cpu = processes.reduce((/** @type {number | null} */ sum, p) => (sum === null || p.cpu === null ? null : f32(sum + Math.max(p.cpu, 0))), 0);
  const memory = (/** @type {readonly Process[]} */ of) => bytes(of.reduce((sum, p) => sum + p.mem, 0));
  const sums = [
    seg(resources.length > 0 && helpers.length > 0 ? `all ${hosts} + ${others}` : `${hosts}, ${others}`, "subtle"),
    seg(` · CPU ${cpuText(cpu)} · MEM ${memory(processes)}`, "dim"),
  ];
  const idle = processes.filter(({ state }) => state?.shown === "idle" && (state.lasted ?? 0) >= LONG_IDLE_MS);
  if (idle.length > 0) sums.push(seg(` · agents idle over 1h: ${plural(idle.length, "host", "hosts")}, ${memory(idle)}`, "dim"));
  return sums;
}

/**
 * RESOURCES of the processes, or null while there is none. `head` sums them
 * up, also while the list is closed and has no rows.
 * @param {Table} table
 * @param {string | null} home
 * @param {number} atMs
 * @param {Order} [order]
 * @param {boolean} [open]
 * @returns {{ title: Seg[], head: Seg[], order: Order, rows: { key: string, cells: Seg[][] }[] } | null}
 */
export function resourcesPane(table, home, atMs, order = "cpu", open = true) {
  const processes = processesOf(table, home, atMs);
  if (processes.length === 0) return null;
  const pane = { title: cardTitle("RESOURCES", null), head: sumsOf(table, processes), order, rows: [] };
  if (!open) return pane;
  // A rate that is not known comes after a zero.
  const [by, then] = order === "cpu" ? /** @type {const} */ (["cpu", "mem"]) : /** @type {const} */ (["mem", "cpu"]);
  const ranked = processes.toSorted((a, b) => (b[by] ?? -1) - (a[by] ?? -1) || (b[then] ?? -1) - (a[then] ?? -1) || byProcess(a.owner, b.owner));
  const total = processes.reduce((/** @type {number | null} */ sum, p) => (sum === null || p[by] === null ? null : sum + p[by]), 0);
  const top = Math.max(25, ...processes.flatMap(({ history }) => history));
  const columns = columnsOf(order);
  /** @param {Process} p */
  const share = (p) => {
    const amount = p[by];
    if (amount === null || total === null || total <= 0) return [seg("—", "shade")];
    const part = amount / total;
    return [...meter(part, 10, "accent"), seg(` ${wholePercent(String(Math.round(part * 100)), part > 0 && part < 1).padStart(4)}`, "text")];
  };
  const rows = ranked.map((p) => {
    const tone = p.provider === null ? "subtle" : providerRole(p.provider);
    /** @type {Record<string, Seg[]>} */
    const cells = {
      cpu: [seg(cpuText(p.cpu), p.cpu === null ? "shade" : cpuRole(p.cpu))],
      share: share(p),
      mem: [seg(bytes(p.mem), "soft")],
      recent: p.history.length > 0 ? bars(p.history, top, tone) : [seg("—", "shade")],
      peak: [seg(p.history.length > 0 ? cpuText(Math.max(...p.history)) : "—", "dim")],
      pid: [seg(String(p.owner.pid), "subtle")],
      agents: stateSegs(p.state),
      app: [seg(p.provider === null ? "—" : providerOf(table.providers, p.provider).label, tone)],
      name: p.name,
    };
    return { key: keyOf(p.owner), cells: columns.map(({ id }) => cells[id] ?? []) };
  });
  return { ...pane, rows };
}
