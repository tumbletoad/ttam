// PROJECTS as the terminal writes it (crates/ttam/src/ui/projects.rs): what
// the sessions of each project did in the last hour, across agent apps and
// accounts. Like RESOURCES it leaves out the filter, and app.css says which
// columns a narrow pane leaves out.
import { byCodePoint, plainPath, rootsOf } from "./agents.js";
import { cardTitle } from "./cards.js";
import { plural, seg, shortPath } from "./cells.js";
import { joined, markSegs, shareSegs, stateAt, stateSegs } from "./resources.js";
import { addEnded, addHour, countedIn, together, totalsOf } from "./timeline.js";

/** @typedef {import("./cells.js").Seg} Seg */
/** @typedef {import("./agents.js").Table} Table */
/** @typedef {import("./resources.js").Column} Column */
/** @typedef {import("./timeline.js").Together} Together */
/** What the list is sorted by. @typedef {(typeof ORDERS)[number]} Order */
/**
 * @typedef {object} Project
 * @property {string | null} folder Null where none is recorded.
 * @property {number} sessions
 * @property {number} ended How many more ended in the hour.
 * @property {number} endedAgo How long ago the last of them did, in ms.
 * @property {Together} spent
 * @property {import("./resources.js").State | null} state What its agents do now, subagents included, if it has any.
 */

const ORDERS = /** @type {const} */ (["worked", "wrote", "waited"]);
/** The heading of its share. @type {Record<Order, string>} */
const SHARE = { worked: "WORK SHARE", wrote: "WROTE SHARE", waited: "WAIT SHARE" };

/** The columns from left to right. SHARE follows the one it is of. @param {Order} order @returns {Column[]} */
export function columnsOf(order) {
  /** @param {string} id @param {string} label @returns {Column} */
  const right = (id, label) => ({ id, label, align: "right" });
  return [
    ...ORDERS.flatMap((by) => [{ ...right(by, by.toUpperCase()), sorts: true }, ...(by === order ? [right("share", SHARE[by])] : [])]),
    { id: "agents", label: "AGENTS", align: "left" },
    right("sessions", "SESSIONS"),
    { id: "folder", label: "PROJECT", align: "left" },
  ];
}

/** Every project, and what all their sessions did together. @param {Table} table @param {number} atMs */
function projectsOf(table, atMs) {
  const { agents, captured_at_ms: end, ended_sessions: ended } = table.snapshot;
  const all = together();
  /** @type {Map<string | null, Project>} */
  const projects = new Map();
  /** The project of a session: in a worktree the same folder of its repository. @param {{ readonly worktree_of: string | null, readonly project: string | null } | undefined} session */
  const projectOf = (session) => {
    const folder = session?.worktree_of ?? session?.project ?? null;
    const key = folder === null ? null : plainPath(folder);
    const project = projects.get(key) ?? { folder, sessions: 0, ended: 0, endedAgo: Infinity, spent: together(), state: null };
    projects.set(key, project);
    return project;
  };
  rootsOf(table).forEach((root, index) => {
    const project = projectOf(agents[root]);
    const state = stateAt(table, index, atMs);
    project.state = project.state === null ? state : joined(project.state, state);
    if (index !== root) return;
    project.sessions += 1;
    addHour([project.spent, all], table, index);
  });
  for (const session of ended) {
    const project = projectOf(session);
    project.ended += 1;
    project.endedAgo = Math.min(project.endedAgo, Math.max(Math.max(atMs, end) - session.last_seen_ms, 0));
    addEnded([project.spent, all], session, end);
  }
  return { projects: [...projects.values()], all };
}

/** What a project is sorted by, or null where that is not known. @param {Together} spent @param {Order} by */
const amountOf = (spent, by) => (by !== "wrote" && spent[by] === 0 && spent.unsure ? null : spent[by]);

/** Those with more before those with less, and one not known last. @param {Order} order @returns {(a: Project, b: Project) => number} */
function byAmount(order) {
  const keys = [order, ...ORDERS.filter((by) => by !== order)];
  return (a, b) => {
    for (const by of keys) {
      const [x, y] = [amountOf(a.spent, by) ?? -1, amountOf(b.spent, by) ?? -1];
      if (x !== y) return y - x;
    }
    return byCodePoint(a.folder ?? "", b.folder ?? "");
  };
}

/** How many projects have a name, and what all sessions did together. @param {readonly Project[]} projects @param {Together} all @returns {Seg[]} */
function sumsOf(projects, all) {
  // How many the sessions without a folder belong to is not known.
  const named = projects.filter(({ folder }) => folder !== null).length;
  const { worked, waited, wrote } = totalsOf(all);
  const counted = countedIn(all);
  return [
    ...(named > 0 ? [seg(plural(named, "project", "projects"), "subtle"), seg(" · worked ", "dim")] : [seg("worked ", "dim")]),
    worked,
    seg(" · waited ", "dim"),
    waited,
    seg(" · wrote ", "dim"),
    wrote,
    ...(counted === null ? [] : [seg(` in ${counted}`, "dim")]),
  ];
}

/**
 * PROJECTS of the sessions, those that ended in the hour included, or null
 * while there is none.
 * @param {Table} table
 * @param {string | null} home
 * @param {number} atMs
 * @param {Order} [order]
 * @param {boolean} [open]
 * @returns {import("./resources.js").List | null}
 */
export function projectsPane(table, home, atMs, order = "worked", open = true) {
  const { projects, all } = projectsOf(table, atMs);
  if (projects.length === 0) return null;
  const columns = columnsOf(order);
  const pane = { title: cardTitle("PROJECTS", "the last hour"), head: sumsOf(projects, all), order, columns, rows: [] };
  if (!open) return pane;
  const rows = projects.sort(byAmount(order)).map(({ folder, sessions, ended, endedAgo, spent, state }) => {
    const { worked, waited, wrote } = totalsOf(spent);
    const name = [folder === null ? seg("no folder recorded", "dim") : seg(shortPath(folder, home), "bright")];
    /** @type {Record<string, Seg[]>} */
    const cells = {
      worked: [worked],
      wrote: [wrote],
      share: shareSegs(amountOf(spent, order), all[order]),
      waited: [waited],
      agents: state === null ? markSegs("▼", "ended", endedAgo, "dim") : stateSegs(state),
      sessions: [...(sessions > 0 ? [seg(String(sessions), "subtle")] : []), ...(ended > 0 ? [seg(`${sessions > 0 ? " " : ""}+${ended}`, "dim")] : [])],
      folder: name,
    };
    return { key: folder === null ? "no folder" : `folder ${plainPath(folder)}`, cells: columns.map(({ id }) => cells[id] ?? []), whole: name };
  });
  return { ...pane, rows };
}
