// PROJECTS as the terminal writes it (crates/ttam/src/ui/projects.rs): what
// the sessions of each project did in the last hour, across agent apps and
// accounts. Like RESOURCES it leaves out the filter, and app.css says which
// columns a narrow pane leaves out.
import { byCodePoint, plainPath, rootsOf } from "./agents.js";
import { cardTitle } from "./cards.js";
import { plural, seg, shortPath } from "./cells.js";
import { joined, shareSegs, stateAt, stateSegs } from "./resources.js";
import { addHour, countedIn, together, totalsOf } from "./timeline.js";

/** @typedef {import("./cells.js").Seg} Seg */
/** @typedef {import("./agents.js").Table} Table */
/** @typedef {import("./resources.js").Column} Column */
/** @typedef {import("./timeline.js").Together} Together */
/** What the list is sorted by. @typedef {"worked" | "wrote"} Order */
/** @typedef {{ folder: string | null, sessions: number, spent: Together, state: import("./resources.js").State }} Project `folder` is null where none is recorded, and `state` is what its agents do now, subagents included. */

/** The columns from left to right. SHARE follows the one it is of. @param {Order} order @returns {Column[]} */
export function columnsOf(order) {
  /** @param {string} id @param {string} label @returns {Column} */
  const right = (id, label) => ({ id, label, align: "right" });
  const [worked, wrote] = [{ ...right("worked", "WORKED"), sorts: true }, { ...right("wrote", "WROTE"), sorts: true }];
  return [
    ...(order === "worked" ? [worked, right("share", "WORK SHARE"), wrote] : [worked, wrote, right("share", "WROTE SHARE")]),
    right("waited", "WAITED"),
    { id: "agents", label: "AGENTS", align: "left" },
    right("sessions", "SESSIONS"),
    { id: "folder", label: "PROJECT", align: "left" },
  ];
}

/** Every project, and what all their sessions did together. @param {Table} table @param {number} atMs */
function projectsOf(table, atMs) {
  const { agents } = table.snapshot;
  const all = together();
  /** @type {Map<string | null, Project>} */
  const projects = new Map();
  rootsOf(table).forEach((root, index) => {
    const session = agents[root];
    // In a worktree the same folder of its repository.
    const folder = session?.worktree_of ?? session?.project ?? null;
    const key = folder === null ? null : plainPath(folder);
    const state = stateAt(table, index, atMs);
    const project = projects.get(key) ?? { folder, sessions: 0, spent: together(), state };
    project.state = joined(project.state, state);
    projects.set(key, project);
    if (index !== root) return;
    project.sessions += 1;
    addHour([project.spent, all], table, index);
  });
  return { projects: [...projects.values()], all };
}

/** What a project is sorted by, or null where that is not known. @param {Together} spent @param {Order | "waited"} by */
const amountOf = (spent, by) => (by !== "wrote" && spent[by] === 0 && spent.unsure ? null : spent[by]);

/** Those with more before those with less, and one not known last. @param {Order} order @returns {(a: Project, b: Project) => number} */
function byAmount(order) {
  const keys = /** @type {const} */ ([order, order === "worked" ? "wrote" : "worked", "waited"]);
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
 * PROJECTS of the sessions, or null while there is none.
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
  const rows = projects.sort(byAmount(order)).map(({ folder, sessions, spent, state }) => {
    const { worked, waited, wrote } = totalsOf(spent);
    const name = [folder === null ? seg("no folder recorded", "dim") : seg(shortPath(folder, home), "bright")];
    /** @type {Record<string, Seg[]>} */
    const cells = {
      worked: [worked],
      wrote: [wrote],
      share: shareSegs(amountOf(spent, order), all[order]),
      waited: [waited],
      agents: stateSegs(state),
      sessions: [seg(String(sessions), "subtle")],
      folder: name,
    };
    return { key: folder === null ? "no folder" : `folder ${plainPath(folder)}`, cells: columns.map(({ id }) => cells[id] ?? []), whole: name };
  });
  return { ...pane, rows };
}
