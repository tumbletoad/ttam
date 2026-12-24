// RESOURCES as the terminal writes it (crates/ttam/src/ui/resources.rs): each
// host and helper, the one that uses the most CPU or memory first, and what
// they use together. app.css says which columns a narrow pane leaves out.
import { SHOWN, bars, byProcess, cpuRole, keyOf, lastedOf, meter, projectOf, providerOf, providerRole, shortAge } from "./agents.js";
import { cardTitle } from "./cards.js";
import { blank, bytes, clean, cpuText, f32, plural, seg, surfaceText, wholePercent } from "./cells.js";

/** @typedef {import("./cells.js").Seg} Seg */
/** @typedef {import("./wire.js").Agent} Agent */
/** @typedef {import("./wire.js").Helper} Helper */
/** @typedef {import("./wire.js").ProcessKey} ProcessKey */
/** @typedef {import("./agents.js").Shown} Shown */
/** @typedef {import("./agents.js").Table} Table */
/** What the list is sorted by. @typedef {"cpu" | "mem"} Order */
/** @typedef {{ shown: Shown, lasted: number | null }} State `lasted` in ms, where that is known. */
/** @typedef {{ state: State, agent: Agent | null }} Host `agent` is the first that no other agent of the process started. */
/** @typedef {{ owner: ProcessKey, cpu: number | null, mem: number, host: Host | null, helper: Helper | null, history: readonly number[] }} Process */
/** @typedef {{ id: string, label: string, align: "left" | "right", sorts?: boolean }} Column Whether its heading sorts the list. */
/** A list that its headings sort: `head` sums it up, also while it is closed and has no rows, and `whole` is the last cell where nothing is cut. Its optional `prefix` stands in for a hidden column. A `row_id` leads to a session in AGENTS. @typedef {{ title: Seg[], head: Seg[], order: string, columns: readonly Column[], rows: readonly { key: string, cells: Seg[][], whole: Seg[], prefix?: Seg | undefined, row_id?: string | null }[] }} List */

/** Hosts whose agents have been idle for this long are added up in the head. */
const LONG_IDLE_MS = 3_600_000;
/** How many of the last readings RECENT CPU shows. */
const READINGS = 12;
/** From the least to the busiest, and then one that waits for you. @type {readonly Shown[]} */
const BUSY = ["idle", "failed", "suspended", "quiet", "unknown", "shell", "working", "waiting"];

/** The columns from left to right. SHARE follows the one it is of. Only a host has recent uses and agents. @param {Order} order @param {boolean} hosts @returns {Column[]} */
export function columnsOf(order, hosts) {
  /** @param {string} id @param {string} label @returns {Column} */
  const right = (id, label) => ({ id, label, align: "right" });
  const share = right("share", order === "cpu" ? "CPU SHARE" : "MEM SHARE");
  const [cpu, mem] = [{ ...right("cpu", "CPU"), sorts: true }, { ...right("mem", "MEM"), sorts: true }];
  return [
    ...(order === "cpu" ? [cpu, share, mem] : [cpu, mem, share]),
    ...(hosts ? [right("recent", "RECENT CPU"), right("peak", "PEAK CPU")] : []),
    right("pid", "PID"),
    ...(hosts ? [/** @type {const} */ ({ id: "agents", label: "AGENTS", align: "left" })] : []),
    { id: "app", label: "PROVIDER", align: "left" },
    { id: "name", label: "PROCESS", align: "left" },
  ];
}

/** What an agent does and for how long. @param {Table} table @param {number} index @param {number} atMs @returns {State} */
export function stateAt({ snapshot, shown }, index, atMs) {
  const agent = /** @type {Agent} */ (snapshot.agents[index]);
  return { shown: /** @type {Shown} */ (shown[index]), lasted: lastedOf(agent, Math.max(atMs, snapshot.captured_at_ms)) };
}

/**
 * What two agents of one process or project do together: what the later one in
 * BUSY does, so they are idle only where each is, and since the last went idle.
 * @param {State} a
 * @param {State} b
 * @returns {State}
 */
export function joined(a, b) {
  const by = BUSY.indexOf(a.shown) - BUSY.indexOf(b.shown);
  if (by !== 0) return by > 0 ? a : b;
  if (a.shown !== "idle") return { shown: a.shown, lasted: a.lasted === null ? b.lasted : Math.max(a.lasted, b.lasted ?? 0) };
  return { shown: "idle", lasted: a.lasted === null || b.lasted === null ? null : Math.min(a.lasted, b.lasted) };
}

/** Every host and then every helper, as the snapshot has them. @param {Table} table @param {number} atMs @returns {Process[]} */
function processesOf(table, atMs) {
  const { snapshot } = table;
  /** @type {Map<string, Host>} */
  const hosts = new Map();
  snapshot.agents.forEach((agent, index) => {
    const state = stateAt(table, index, atMs);
    const own = table.owned(index).kind === "in_parent" ? null : agent;
    const host = hosts.get(keyOf(agent.owner));
    hosts.set(keyOf(agent.owner), host === undefined ? { state, agent: own } : { state: joined(host.state, state), agent: host.agent ?? own });
  });
  return [
    ...snapshot.resources.map((r) => ({
      owner: r.owner,
      cpu: r.cpu_percent === null ? null : f32(r.cpu_percent),
      mem: r.rss_bytes,
      host: hosts.get(keyOf(r.owner)) ?? null,
      helper: null,
      history: r.cpu_history,
    })),
    ...snapshot.helpers.map((h) => ({ owner: h.owner, cpu: h.cpu_percent === null ? null : f32(h.cpu_percent), mem: h.rss_bytes, host: null, helper: h, history: [] })),
  ];
}

/** What PROCESS says of a process, and the `whole` of it, which its title says. @param {Table} table @param {Process} process @param {string | null} home @returns {{ name: Seg[], whole: Seg[] }} */
function nameOf(table, { owner, host, helper }, home) {
  const plain = (/** @type {Seg[]} */ name) => ({ name, whole: name });
  if (helper !== null) return plain([seg("helper · ", "subtle"), seg(clean(helper.label), "text"), ...(helper.detail === null ? [] : [seg(` · ${clean(helper.detail)}`, "dim")])]);
  const agent = host?.agent ?? null;
  if (agent === null) return plain([seg("host", "dim")]);
  const threads = table.hostRoots.get(keyOf(owner)) ?? 0;
  if (threads > 1) return plain([seg(`${threads} threads · shared host`, "bright", "bold")]);
  const surface = surfaceText(agent.surface);
  /** @type {Seg[]} */
  const name = [seg(clean(agent.name), "bright")];
  if (surface !== null) name.push(seg(` · ${surface}`, "dim"));
  if (agent.project === null) return plain(name);
  name.push(seg(" · ", "subtle"));
  const { segs: [folder, ...branch], own } = projectOf(table, agent, agent.project, home);
  const at = (/** @type {Seg | undefined} */ path) => [...name, seg(path?.[0] ?? "", "subtle"), ...branch];
  return { name: at(own?.always === true ? own.path : folder), whole: own === undefined ? at(folder) : [...at(folder), blank("  "), own.path] };
}

/** What agents do together, and for how long where that has a time. @param {State} state @returns {Seg[]} */
export function stateSegs(state) {
  const { glyph, label, role } = SHOWN[state.shown];
  return markSegs(glyph, label, state.shown === "quiet" || state.shown === "suspended" ? null : state.lasted, role);
}

/** A state in AGENTS, with its time at the end. @param {string} glyph @param {string} label @param {number | null} ms @param {string} role @returns {Seg[]} */
export function markSegs(glyph, label, ms, role) {
  const time = ms === null ? "" : shortAge(ms);
  return [seg(glyph, role, "drawn"), seg(` ${label}${time.padStart(12 - label.length)}`, role)];
}

/** SHARE: a bar and the percentage, where both are known. @param {number | null} amount @param {number | null} total @returns {Seg[]} */
export function shareSegs(amount, total) {
  if (amount === null || total === null || total <= 0) return [seg("—", "shade")];
  const part = amount / total;
  return [...meter(part, 10, "accent"), seg(` ${wholePercent(String(Math.round(part * 100)), part > 0 && part < 1).padStart(4)}`, "text")];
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
  const idle = processes.filter(({ host }) => host?.state.shown === "idle" && (host.state.lasted ?? 0) >= LONG_IDLE_MS);
  if (idle.length > 0) sums.push(seg(` · agents idle over 1h: ${plural(idle.length, "host", "hosts")}, ${memory(idle)}`, "dim"));
  return sums;
}

/**
 * RESOURCES of the processes, or null while there is none.
 * @param {Table} table
 * @param {string | null} home
 * @param {number} atMs
 * @param {Order} [order]
 * @param {boolean} [open]
 * @returns {List | null}
 */
export function resourcesPane(table, home, atMs, order = "cpu", open = true) {
  const processes = processesOf(table, atMs);
  if (processes.length === 0) return null;
  const columns = columnsOf(order, table.snapshot.resources.length > 0);
  const pane = { title: cardTitle("RESOURCES", null), head: sumsOf(table, processes), order, columns, rows: [] };
  if (!open) return pane;
  // A rate that is not known comes after a zero.
  const [by, then] = order === "cpu" ? /** @type {const} */ (["cpu", "mem"]) : /** @type {const} */ (["mem", "cpu"]);
  const ranked = processes.toSorted((a, b) => (b[by] ?? -1) - (a[by] ?? -1) || (b[then] ?? -1) - (a[then] ?? -1) || byProcess(a.owner, b.owner));
  const total = processes.reduce((/** @type {number | null} */ sum, p) => (sum === null || p[by] === null ? null : sum + p[by]), 0);
  const recentOf = (/** @type {Process} */ p) => p.history.slice(-READINGS).map(f32);
  const top = Math.max(25, ...processes.flatMap(recentOf));
  const rows = ranked.map((p) => {
    const provider = (p.helper ?? p.host?.agent)?.provider ?? null;
    const tone = provider === null ? "subtle" : providerRole(provider);
    const recent = recentOf(p);
    const { name, whole } = nameOf(table, p, home);
    /** @type {Record<string, Seg[]>} */
    const cells = {
      cpu: [seg(cpuText(p.cpu), p.cpu === null ? "shade" : cpuRole(p.cpu))],
      share: shareSegs(p[by], total),
      mem: [seg(bytes(p.mem), "soft")],
      recent: recent.length > 0 ? bars(recent, top, tone) : [seg("—", "shade")],
      peak: [seg(recent.length > 0 ? cpuText(Math.max(...recent)) : "—", "dim")],
      pid: [seg(String(p.owner.pid), "subtle")],
      agents: p.host === null ? [] : stateSegs(p.host.state),
      app: [seg(provider === null ? "—" : providerOf(table.providers, provider).label, tone)],
      name,
    };
    return { key: keyOf(p.owner), cells: columns.map(({ id }) => cells[id] ?? []), whole };
  });
  return { ...pane, rows };
}
