// The AGENTS pane as the terminal view builds it (crates/ttam/src/ui/view.rs, table.rs
// and table/groups.rs): groups per provider and home, each session's tree of
// subagents, who owns which process, and every cell's text and role, at a width where
// nothing is cut. app.css sizes the columns, cuts their text and leaves
// columns out on a narrow page; CONTEXT and LAST also carry the short form a
// narrow table shows.
import { age, ageCells, blank, bytes, clean, contextShare, f32, fixed, lineOf, percent, plural, said, seg, shortEffort, shortModel, shortPath, spinner, surfaceText, takeWidth, tokens, toolLabel, trim } from "./cells.js";

/** @typedef {import("./cells.js").Seg} Seg */
/** @typedef {import("./wire.js").Snapshot} Snapshot */
/** @typedef {import("./wire.js").Agent} Agent */
/** @typedef {import("./wire.js").ProcessKey} ProcessKey */
/** @typedef {import("./wire.js").ResourceUsage} ResourceUsage */
/** @typedef {import("./wire.js").ProviderInfo} ProviderInfo */
/** @typedef {import("./plan.js").GroupUsage} GroupUsage */

/** @typedef {"state" | "surface" | "agent" | "project" | "model" | "context" | "last" | "up" | "cpu" | "mem" | "pid"} Column */

/** AGENTS.md fixes this order; whatever is shown keeps it. @type {readonly Column[]} */
const COLUMN_ORDER = ["state", "surface", "agent", "project", "model", "context", "last", "up", "cpu", "mem", "pid"];

/** Each column's header, and the short one a narrow table writes. @type {Readonly<Record<Column, { label: string, short?: string, align: "left" | "right" }>>} */
const HEADERS = {
  state: { label: "STATE", align: "left" },
  surface: { label: "SURFACE", align: "left" },
  agent: { label: "AGENT", align: "left" },
  project: { label: "PROJECT", align: "left" },
  model: { label: "MODEL", align: "left" },
  context: { label: "CONTEXT", align: "left" },
  last: { label: "LAST ACTIVITY", short: "LAST", align: "left" },
  up: { label: "UP", align: "right" },
  cpu: { label: "CPU", align: "left" },
  mem: { label: "MEM", align: "right" },
  pid: { label: "PID", align: "right" },
};

/** What a row's STATE says, from its activity and how long it has been silent. */
export const SHOWN = {
  working: { label: "working", glyph: "⠹", role: "green" },
  waiting: { label: "waiting", glyph: "◆", role: "yellow" },
  shell: { label: "shell", glyph: "❯", role: "accent" },
  failed: { label: "failed", glyph: "✗", role: "red" },
  idle: { label: "idle", glyph: "○", role: "dim" },
  suspended: { label: "suspended", glyph: "‖", role: "purple" },
  quiet: { label: "quiet", glyph: "…", role: "orange" },
  unknown: { label: "unknown", glyph: "?", role: "shade" },
};
/** @typedef {keyof typeof SHOWN} Shown */

/** What one time in a state and several are called, where the session stands still in it until someone does something. @type {Readonly<Partial<Record<Shown, readonly [string, string]>>>} */
export const PAUSE = { waiting: ["wait", "waits"], failed: ["failed period", "failed periods"], suspended: ["stop", "stops"] };

/** The errors that end a turn, as the wire names them. @type {Readonly<Record<string, string>>} */
const FAILURES = { usage_limit: "usage limit", rate_limit: "rate limit", server_error: "server error", sign_in: "sign-in refused" };

/** What an error that ended a turn is called. One this page does not know is an error. @param {string} failure */
const failureLabel = (failure) => (Object.hasOwn(FAILURES, failure) ? /** @type {string} */ (FAILURES[failure]) : "error");

/** What a waiting row asks of you, by the wire's name for it. @type {ReadonlyMap<string, string>} */
const ASKS = new Map([["approval", "approve"], ["question", "answer"], ["dialog", "dialog"]]);

/** Unknown requests have no label. @param {Agent["waiting_for"]} reason */
export const requestLabel = (reason) => (reason === null ? null : ASKS.get(reason) ?? null);

/** @param {Agent} agent */
const asksOf = (agent) => requestLabel(agent.waiting_for);

/** The label in STATE for a single session. @param {Shown} shown @param {Agent} agent */
export const stateLabel = (shown, agent) => asksOf(agent) ?? SHOWN[shown].label;

/** What a row did last: the error that ended its turn, else its newest tool. @param {Agent} agent */
function didLast({ failure, last_tool: tool }) {
  if (failure !== null) return failureLabel(failure);
  return tool === null ? null : toolLabel(tool);
}

/** The activities the wire writes today. @type {ReadonlySet<string>} */
const ACTIVITIES = new Set(["working", "waiting", "shell", "failed", "idle", "suspended", "unknown"]);

/** An activity as a state. One this page does not know is unknown. @param {string} activity @returns {Shown} */
export const stateOf = (activity) => (ACTIVITIES.has(activity) ? /** @type {Shown} */ (activity) : "unknown");

/** Whether a time is known and long ago. @param {number | null} at @param {number} atMs @param {number} quietAfterMs */
const isLongAgo = (at, atMs, quietAfterMs) => at !== null && atMs - at >= quietAfterMs;

/** The newest record of an agent: what it did, or a model call or output that was counted. Null where what it did last is not known. @param {Agent} agent */
const recordedAt = ({ last_activity_ms: last, usage }) => (last === null ? null : Math.max(last, usage.observed_at_ms ?? 0, usage.context_observed_at_ms ?? 0));

/**
 * The state a row shows. An activity this page does not know is unknown, and
 * no rule of the terminal reads it: the quiet rule knows only the values the
 * terminal applies it to.
 * @param {Agent} agent
 * @param {number} atMs
 * @param {number} quietAfterMs
 * @returns {Shown}
 */
export function shownOf(agent, atMs, quietAfterMs) {
  const { activity } = agent;
  if (!ACTIVITIES.has(activity)) return "unknown";
  const silent = isLongAgo(agent.last_activity_ms, atMs, quietAfterMs);
  // Display only: liveness and the counts of verified rows never change.
  if ((activity === "working" || activity === "unknown") && agent.liveness === "reported" && silent) return "quiet";
  return stateOf(activity);
}

/**
 * How long a row has been in its state, where that is known. A session that
 * was resumed can have gone idle before it started here.
 * @param {Agent} agent
 * @param {number} atMs
 */
export function lastedOf({ activity_since_ms: since, started_at_ms: started }, atMs) {
  return since === null ? null : Math.max(atMs - Math.max(since, started ?? 0), 0);
}

/**
 * How long a row has been in a state that STATE dates: a turn, a wait for
 * you or a command. LAST ACTIVITY dates the others.
 * @param {Shown} shown
 * @param {Agent} agent
 * @param {number} atMs
 */
function stateAge(shown, agent, atMs) {
  return ["working", "waiting", "shell"].includes(shown) ? lastedOf(agent, atMs) : null;
}

/** An age beside a state, in its largest unit. @param {number} ms */
export function shortAge(ms) {
  const s = Math.floor(ms / 1000);
  return s < 3600 ? age(ms) : s < 86_400 ? `${Math.floor(s / 3600)}h` : `${Math.min(Math.floor(s / 86_400), 999)}d`;
}

/** A state, how long it has been so, where that is known, and the error that brought it about or what it asks of you. @param {Shown} shown @param {Agent} agent @param {number} atMs */
export function stateText(shown, agent, atMs) {
  const { label } = SHOWN[shown];
  const lasted = lastedOf(agent, atMs);
  const state = shown === "quiet" || lasted === null ? label : `${label} for ${age(lasted)}`;
  const why = agent.failure === null ? asksOf(agent) : failureLabel(agent.failure);
  return why === null ? state : `${state}: ${why}`;
}

/**
 * What the page knows of a provider. One this build of the page does not
 * know is named by its raw id.
 * @param {readonly ProviderInfo[]} providers
 * @param {string} id
 */
export function providerOf(providers, id) {
  const index = providers.findIndex((p) => p.id === id);
  const info = providers[index];
  return info === undefined
    ? { rank: providers.length, id, label: id, product: id, title: id, aliases: /** @type {readonly string[]} */ ([]) }
    : { rank: index, id, label: info.label, product: info.product, title: info.title, aliases: info.default_aliases };
}

/** Whether a home label reads as the provider's default home. @param {ReturnType<typeof providerOf>} provider @param {string} label */
export function isDefaultLabel(provider, label) {
  const reads = (/** @type {string} */ text) => {
    const lower = trim(text).toLowerCase();
    return lower === "" || lower === "default" || lower === provider.id || provider.aliases.includes(lower);
  };
  return reads(label) || reads(labelRest(provider.label, label));
}

/**
 * A home's name in the views: the product for the default home, else the
 * home's label, after the provider unless the label begins with it.
 * @param {ReturnType<typeof providerOf>} provider
 * @param {string} label
 */
export function homeName(provider, label) {
  if (isDefaultLabel(provider, label)) return provider.product;
  const cleaned = lineOf(label);
  return labelRest(provider.label, cleaned) === cleaned ? `${provider.label} · ${cleaned}` : cleaned;
}

/** A name without the provider's name in front (`codex-work` gives `work`), else the whole name. @param {string} label @param {string} name */
export function labelRest(label, name) {
  const head = name.slice(0, label.length);
  if (head.length !== label.length || head.toLowerCase() !== label.toLowerCase()) return name;
  const rest = name.slice(label.length);
  if (!/^[-_ ·]/u.test(rest)) return name;
  const kept = rest.replace(/^[-_ ·]+/u, "");
  return kept === "" ? name : kept;
}

/**
 * Whether every one of `words` is somewhere in what an agent's record or its
 * row says (crates/ttam/src/ui/view.rs, matches_filter).
 * @param {Agent} agent @param {Shown} shown @param {string} provider Its label.
 * @param {string | null} surfaceLabel @param {readonly string[]} words
 */
function matches(agent, shown, provider, surfaceLabel, words) {
  const { model, last_tool: tool, failure, surface } = agent;
  return matchesWords(words, [
    agent.name,
    provider,
    agent.profile,
    agent.conversation.session_id,
    agent.project,
    agent.branch,
    agent.worktree_of,
    model,
    agent.effort,
    agent.agent_type,
    surface,
    tool,
    SHOWN[shown].label,
    agent.liveness === "reported" ? "reported" : "verified",
    agent.owner.pid,
    surfaceLabel,
    model === null ? null : modelText(agent, model),
    tool === null ? null : toolLabel(tool),
    failure === null ? null : failureLabel(failure),
    asksOf(agent),
  ]);
}

/** Text as a filter compares it: what a line shows of it, in lower case. @param {string} text */
const asShown = (text) => clean(text).toLowerCase();

/** Whether every one of `words`, a table's, is somewhere in what `said` shows. @param {readonly string[]} words @param {readonly (string | number | null | undefined)[]} said */
export function matchesWords(words, said) {
  const text = asShown(said.join(" "));
  return words.every((word) => text.includes(word));
}

/** Strings in the byte order of their UTF-8, as Rust sorts them. @param {string} a @param {string} b */
export function byCodePoint(a, b) {
  if (a === b) return 0;
  // Equal code points occupy the same number of UTF-16 units on both sides.
  for (let i = 0; i < a.length && i < b.length;) {
    const x = /** @type {number} */ (a.codePointAt(i));
    const y = /** @type {number} */ (b.codePointAt(i));
    if (x !== y) return x - y;
    i += x > 0xffff ? 2 : 1;
  }
  return a.length - b.length;
}

/** @param {ProcessKey} key */
export const keyOf = (key) => `${key.pid}:${key.started}`;

/** Process keys in the terminal's order: by PID, then by creation identity. @param {ProcessKey} a @param {ProcessKey} b */
export function byProcess(a, b) {
  if (a.pid !== b.pid) return a.pid - b.pid;
  const [x, y] = [BigInt(a.started), BigInt(b.started)];
  return x < y ? -1 : x > y ? 1 : 0;
}

/** Ancestor levels whose lines a row draws: a deeper row draws the last one only. */
const DRAWN_LEVELS = 5;

/**
 * @typedef {object} TreeRow
 * @property {number} index The agent's index in the snapshot.
 * @property {number} depth
 * @property {readonly boolean[]} lines For the nearest ancestor levels below the root, at most DRAWN_LEVELS: whether its line continues.
 * @property {boolean} last
 */

/** A row's tree connectors: `├─ └─ │`. @param {TreeRow} row */
function treePrefix(row) {
  if (row.depth === 0) return "";
  /** @type {string[]} */
  const parts = row.lines.map((more) => (more ? "│  " : "   "));
  parts.push(row.last ? "└─ " : "├─ ");
  // Keep the last two levels; never show a deep row at a shallow depth.
  return row.depth > DRAWN_LEVELS + 1 ? `…${parts.slice(-2).join("")}` : parts.join("");
}

/**
 * Each root with its subtree, depth first, without a cycle's repeats.
 * @param {readonly number[]} roots
 * @param {ReadonlyMap<number, number[]>} children
 * @param {Set<number>} visited
 * @param {TreeRow[]} rows
 */
function appendTree(roots, children, visited, rows) {
  // A stack, not recursion: a long parent chain must not overflow it.
  /** @type {TreeRow[]} */
  const pending = [...roots].reverse().map((index) => ({ index, depth: 0, lines: [], last: true }));
  for (let next = pending.pop(); next !== undefined; next = pending.pop()) {
    const { index, depth, lines, last } = next;
    if (visited.has(index)) continue;
    visited.add(index);
    const kids = (children.get(index) ?? []).filter((kid) => !visited.has(kid));
    const childLines = depth === 0 ? lines : [...lines.slice(1 - DRAWN_LEVELS), !last];
    rows.push(next);
    for (let n = kids.length - 1; n >= 0; n -= 1) {
      pending.push({ index: /** @type {number} */ (kids[n]), depth: depth + 1, lines: childLines, last: n + 1 === kids.length });
    }
  }
}

/**
 * @typedef {{ kind: "group", provider: string, home: string, profile: string, sessions: number, subagents: number, hosts: ProcessKey[] }
 *   | { kind: "host", provider: string, home: string, host: ProcessKey }
 *   | { kind: "agent", row: TreeRow }} Line
 */

/**
 * The snapshot as the terminal's table sees it.
 * @param {Snapshot} snapshot
 * @param {readonly ProviderInfo[]} providers
 * @param {number} atMs
 * @param {number} quietAfterMs
 * @param {string} [filter] Words that a row must match, or a row below it.
 */
export function tableOf(snapshot, providers, atMs, quietAfterMs, filter = "") {
  const agents = snapshot.agents;
  const shown = agents.map((agent) => shownOf(agent, atMs, quietAfterMs));
  /** @type {Map<string, number>} */
  const byId = new Map();
  agents.forEach((agent, index) => byId.set(agent.row_id, index));
  const parents = agents.map(({ parent_row_id: id }, index) => {
    const parent = id === null ? undefined : byId.get(id);
    return parent === index ? undefined : parent;
  });
  const parentOf = (/** @type {number} */ index) => parents[index];
  const agentAt = (/** @type {number} */ index) => /** @type {Agent} */ (agents[index]);
  // The agents of which something was recorded lately, or of one below them.
  const heard = new Set();
  agents.forEach((agent, index) => {
    if (isLongAgo(recordedAt(agent), atMs, quietAfterMs)) return;
    for (let i = /** @type {number | undefined} */ (index); i !== undefined && !heard.has(i); i = parentOf(i)) heard.add(i);
  });
  const silent = shown.map((shown, index) => shown === "working" && !heard.has(index));
  const isRoot = parents.map((parent) => parent === undefined);
  const owners = agents.map((agent) => keyOf(agent.owner));
  const ownerAt = (/** @type {number} */ index) => /** @type {string} */ (owners[index]);
  const inParent = parents.map((parent, index) => parent !== undefined && owners[parent] === owners[index]);
  /** Rows a process hosts that are not an in-process subagent of another of its rows. */
  const hostRoots = new Map();
  owners.forEach((owner, index) => {
    if (!inParent[index]) hostRoots.set(owner, (hostRoots.get(owner) ?? 0) + 1);
  });
  const resources = new Map(snapshot.resources.map((r) => [keyOf(r.owner), r]));
  const labels = agents.map((agent) => surfaceText(agent.surface));
  // A repeated label stays searchable even when the child omits it.
  const surface = labels.map((own, index) => {
    const parent = parentOf(index);
    return parent !== undefined && labels[parent] === own ? null : own;
  });

  const words = asShown(filter).split(/\p{White_Space}+/u).filter((word) => word !== "");
  /** @type {Set<number>} */
  const found = new Set();
  agents.forEach((agent, index) => {
    if (words.length === 0 || matches(agent, /** @type {Shown} */ (shown[index]), providerOf(providers, agent.provider).label, labels[index] ?? null, words)) {
      found.add(index);
    }
  });
  /** Those above a match in its home's tree, which show where it belongs. @type {Set<number>} */
  const parentsOnly = new Set();
  for (const index of found) {
    const home = agentAt(index).home_id;
    for (let i = parentOf(index); i !== undefined && agentAt(i).home_id === home && !found.has(i) && !parentsOnly.has(i); i = parentOf(i)) parentsOnly.add(i);
  }

  // A group per home, in the order of `homes`, where PLAN lists the accounts.
  // A home that is not listed follows its provider's listed homes, by label.
  const listed = new Map(snapshot.homes.map((home, at) => [home.id, at]));
  /** @type {Map<string, { rank: number, id: string, home: string, at: number, profile: string, members: number[] }>} */
  const groups = new Map();
  agents.forEach((agent, index) => {
    const group = groups.get(agent.home_id) ?? {
      ...providerOf(providers, agent.provider),
      home: agent.home_id,
      at: listed.get(agent.home_id) ?? Infinity,
      profile: agent.profile,
      members: [],
    };
    group.members.push(index);
    groups.set(agent.home_id, group);
  });
  const ordered = [...groups.values()].sort(
    (a, b) => a.rank - b.rank || byCodePoint(a.id, b.id) || (a.at === b.at ? 0 : a.at < b.at ? -1 : 1) || byCodePoint(a.profile, b.profile) || byCodePoint(a.home, b.home),
  );
  /** @type {Line[]} */
  const lines = [];
  for (const group of ordered) {
    const members = group.members.filter((index) => found.has(index) || parentsOnly.has(index)).sort((a, b) => {
      const [x, y] = [agentAt(a).started_at_ms ?? Infinity, agentAt(b).started_at_ms ?? Infinity];
      return x !== y ? (x < y ? -1 : 1) : byCodePoint(agentAt(a).row_id, agentAt(b).row_id);
    });
    if (members.length === 0) continue;
    const inGroup = new Set(members);
    /** @type {Map<number, number[]>} */
    const children = new Map();
    for (const index of members) {
      const parent = parentOf(index);
      if (parent === undefined || !inGroup.has(parent)) continue;
      const kids = children.get(parent);
      if (kids === undefined) children.set(parent, [index]);
      else kids.push(index);
    }
    /** @type {TreeRow[]} */
    const tree = [];
    const visited = new Set();
    const top = members.filter((index) => {
      const parent = parentOf(index);
      return parent === undefined || !inGroup.has(parent);
    });
    appendTree(top, children, visited, tree);
    // Malformed cycles stay visible as top-level rows.
    appendTree(members.filter((index) => !visited.has(index)), children, visited, tree);
    const sessions = tree.filter((row) => row.depth === 0).length;
    /** @type {Map<string, ProcessKey>} */
    const shared = new Map();
    for (const row of tree) {
      const owner = agentAt(row.index).owner;
      const key = ownerAt(row.index);
      if ((hostRoots.get(key) ?? 0) >= 2) shared.set(key, owner);
    }
    const hosts = [...shared.values()].sort(byProcess);
    lines.push({ kind: "group", provider: group.id, home: group.home, profile: group.profile, sessions, subagents: tree.length - sessions, hosts });
    for (const host of hosts.slice(1)) lines.push({ kind: "host", provider: group.id, home: group.home, host });
    for (const row of tree) lines.push({ kind: "agent", row });
  }

  /**
   * Where a row's process numbers come from: its own process, a host that
   * several rows share and whose numbers show once on the group's line, or
   * the row above, whose in-process subagent it is.
   * @param {number} index
   * @returns {{ kind: "own", resource: ResourceUsage | null } | { kind: "hosted", host: ProcessKey } | { kind: "in_parent" }}
   */
  const owned = (index) => {
    const agent = agentAt(index);
    if (inParent[index]) return { kind: "in_parent" };
    const owner = ownerAt(index);
    if ((hostRoots.get(owner) ?? 0) >= 2) return { kind: "hosted", host: agent.owner };
    return { kind: "own", resource: resources.get(owner) ?? null };
  };

  // No need to compare folders until a pane shows a linked worktree.
  /** @type {ReturnType<typeof projectFolders> | undefined} */
  let folders;
  /** @param {string} repository @param {string} branch */
  function needsOwnPath(repository, branch) {
    folders ??= projectFolders(agents);
    return (folders.get(sureOf(plainPath(repository), branch))?.size ?? 0) > 1;
  }

  return { snapshot, providers, shown, silent, parentOf, isRoot, hostRoots, resources, surface, lines, words, filtered: words.length > 0, found, parentsOnly, needsOwnPath, owned };
}

/**
 * A visible worktree can clash with any session, even an ordinary checkout
 * outside the filter. Sessions sharing a folder count once.
 * @param {readonly Agent[]} agents
 */
function projectFolders(agents) {
  /** @type {Map<string, Set<string>>} */
  const alike = new Map();
  for (const { project, branch, worktree_of } of agents) {
    if (project === null || branch === null) continue;
    const path = plainPath(project);
    for (const named of worktree_of === null ? [path] : [path, plainPath(worktree_of)]) {
      const sure = sureOf(named, branch);
      alike.set(sure, (alike.get(sure) ?? new Set()).add(path));
    }
  }
  return alike;
}

/** The cells that a folder and a branch each have at least where PROJECT shows both (app.css). */
const SURE = 9;

/** A path by which two folders are compared: Windows takes both separators, and a drive in either case. @param {string} path */
export const plainPath = (path) => path.replaceAll("\\", "/").replace(/\/+$/u, "").replace(/^[a-z]:/u, (drive) => drive.toUpperCase());

/** What is sure to show of a folder, which keeps its end, and of its branch. @param {string} folder From plainPath. @param {string} branch */
const sureOf = (folder, branch) => JSON.stringify([takeWidth(folder, SURE, true).text, takeWidth(clean(branch), SURE).text]);

/** @typedef {ReturnType<typeof tableOf>} Table */

/** The agent at the top above each one, in its own home. @param {Table} table @returns {number[]} */
export function rootsOf({ snapshot: { agents }, parentOf }) {
  /** @type {(number | undefined)[]} */
  const roots = agents.map(() => undefined);
  return agents.map(({ home_id: home }, index) => {
    /** @type {number[]} */
    const path = [];
    let at = index;
    while (roots[at] === undefined) {
      // Its own until its top is known, which ends a cycle.
      roots[at] = at;
      path.push(at);
      const parent = parentOf(at);
      if (parent === undefined || agents[parent]?.home_id !== home) break;
      at = parent;
    }
    const root = roots[at] ?? at;
    for (const below of path) roots[below] = root;
    return root;
  });
}

/** The top bar's counts. @param {Table} table */
export function countsOf(table) {
  const counts = { agents: 0, subagents: 0, working: 0, waiting: 0, shell: 0, failed: 0, idle: 0, suspended: 0, quiet: 0, unknown: 0 };
  table.shown.forEach((shown, index) => {
    if (table.isRoot[index]) counts.agents += 1;
    else counts.subagents += 1;
    counts[shown] += 1;
  });
  return counts;
}

/**
 * What the table holds: which columns some value fills, the form of
 * CONTEXT, with separate room for a meter and for an output alongside
 * context, and the cells of LAST's and STATE's ages.
 * @param {Table} table
 * @param {number} atMs
 */
function planOf(table, atMs) {
  const { snapshot } = table;
  /** @type {number[]} */
  const lastAges = [];
  /** @type {number[]} */
  const stateAges = [];
  /** @type {Record<Column, boolean>} */
  const present = { state: true, surface: false, agent: true, project: false, model: false, context: false, last: false, up: false, cpu: false, mem: false, pid: false };
  const context = { meter: false, delta: false };
  let cpuDigits = 4;
  /** @param {ResourceUsage | null | undefined} resource */
  function measureProcess(resource) {
    present.pid = true;
    if (!resource) return;
    present.cpu = present.mem = true;
    if (resource.cpu_percent !== null) cpuDigits = Math.max(cpuDigits, percent(resource.cpu_percent).length);
  }
  for (const line of table.lines) {
    if (line.kind === "group") {
      // Shared hosts draw their CPU, memory and PID in the table's own columns.
      for (const host of line.hosts) {
        present.cpu = true;
        measureProcess(table.resources.get(keyOf(host)));
      }
      continue;
    }
    if (line.kind !== "agent") continue;
    const { index, depth } = line.row;
    const agent = /** @type {Agent} */ (snapshot.agents[index]);
    const since = stateAge(/** @type {Shown} */ (table.shown[index]), agent, atMs);
    if (since !== null) stateAges.push(since);
    present.last ||= agent.last_activity_ms !== null || didLast(agent) !== null;
    if (agent.last_activity_ms !== null) lastAges.push(atMs - agent.last_activity_ms);
    const measured = agent.usage.context_tokens !== null;
    const output = (agent.usage.output_since_start ?? 0) > 0;
    present.context ||= measured || output || agent.shared_with !== null;
    context.delta ||= measured && output;
    context.meter ||= measured && (agent.usage.context_capacity ?? 0) > 0;
    present.model ||= agent.model !== null;
    present.up ||= agent.started_at_ms !== null;
    const owned = table.owned(index);
    if (owned.kind === "own") measureProcess(owned.resource);
    present.project ||= depth === 0 && (agent.project ?? "") !== "";
    present.surface ||= (table.surface[index] ?? "") !== "";
  }
  return {
    columns: COLUMN_ORDER.filter((column) => present[column]),
    context,
    cpuDigits,
    lastAge: ageCells(lastAges),
    stateAge: stateAges.reduce((cells, ms) => Math.max(cells, shortAge(ms).length), 3),
  };
}

/** @typedef {ReturnType<typeof planOf>} Plan */

/** A row's name, after its kind for a subagent whose kind says more. @param {Agent} agent @param {number} depth */
export function nameText(agent, depth) {
  const name = lineOf(agent.name);
  const kind = said(agent.agent_type);
  return depth > 0 && kind !== null && kind !== name ? `${kind} · ${name}` : name;
}

/** A model and its effort. @param {Agent} agent @param {string} model */
function modelText(agent, model) {
  const effort = shortEffort(agent.effort);
  return effort === null ? shortModel(model) : `${shortModel(model)}·${effort}`;
}

/** The agent's name behind its place in the tree; it recedes for a stopped one, and for one that only shows where a match belongs. @param {Table} table @param {TreeRow} row @returns {Seg[]} */
export function nameSegs(table, row) {
  const agent = /** @type {Agent} */ (table.snapshot.agents[row.index]);
  const segs = [seg(treePrefix(row), "track", row.depth === 0 ? "drawn" : "as:subagent")];
  const name = lineOf(agent.name);
  const text = nameText(agent, row.depth);
  if (text !== name) {
    segs.push(seg(text.slice(0, -name.length - " · ".length), providerRole(agent.provider)), seg(" · ", "dim"));
  }
  segs.push(table.shown[row.index] === "suspended" || table.parentsOnly.has(row.index) ? seg(name, "dim") : row.depth === 0 ? seg(name, "bright", "bold") : seg(name, "text"));
  return segs;
}

/** @param {number} ago @param {boolean} silent */
const lastAgeRole = (ago, silent) => (silent ? "orange" : ago < 10_000 ? "green" : ago < 300_000 ? "text" : "subtle");
/** CPU percentages under 1% recede. @param {number} cpu An f32. */
export const cpuRole = (cpu) => (cpu >= 1 ? "text" : "dim");

/** @param {string} provider */
export const providerRole = (provider) => `provider-${provider}`;

/** Green below 60%, yellow from 60%, red from 90%. @param {number} fraction */
export const severity = (fraction) => (fraction >= 0.9 ? "red" : fraction >= 0.6 ? "yellow" : "green");

/** A heavy-line meter: the filled part, in its severity or `role`, on an empty track. @param {number} fraction @param {number} cells @param {string} [role] @returns {Seg[]} */
export function meter(fraction, cells, role) {
  const share = Math.min(Math.max(fraction, 0), 1);
  let filled = Math.round(share * cells);
  if (share > 0) filled = Math.max(filled, 1);
  return [seg("━".repeat(filled), role ?? severity(share), "drawn"), seg("━".repeat(cells - filled), "track", "drawn")];
}

const SPARK = ["▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];

/** CPU history, newest on the right, scaled to at least 25%. @param {readonly number[]} values @param {string} role @returns {Seg[]} */
function sparkline(values, role) {
  const shown = values.slice(-7).map(f32);
  return bars(shown, Math.max(25, ...shown), role);
}

/** A bar for each of `values`, f32s, up to `top`. @param {readonly number[]} values @param {number} top @param {string} role @returns {Seg[]} */
export function bars(values, top, role) {
  return values.map((value) => {
    const level = Math.min(Math.round(f32(f32(Math.max(value, 0) / top) * (SPARK.length - 1))), SPARK.length - 1);
    return seg(/** @type {string} */ (SPARK[level]), level === 0 ? "track" : role, "drawn");
  });
}

/** Align the last bar and the end of the rate across rows. @param {ResourceUsage} r @param {string} provider @param {number} digits @returns {Seg[]} */
function cpuSegs(r, provider, digits) {
  const spark = sparkline(r.cpu_history, providerRole(provider));
  /** @type {Seg[]} */
  const segs = spark.length < 7 ? [blank(" ".repeat(7 - spark.length))] : [];
  segs.push(...spark);
  const rate = r.cpu_percent === null ? "—" : percent(r.cpu_percent);
  segs.push(seg(` ${rate.padStart(digits)}`, r.cpu_percent === null ? "shade" : cpuRole(f32(r.cpu_percent))));
  return segs;
}

/** Four cells after the plus, including the unit. @param {number} count */
function shortCount(count) {
  if (count < 999_500) return tokens(count);
  let value = count / 1e6;
  for (const unit of ["M", "G", "T", "P"]) {
    if (value < 999.5) return `${fixed(value, value < 9.95 ? 1 : 0)}${unit}`;
    value /= 1e3;
  }
  throw new RangeError("Token count exceeds the wire range");
}

/** @param {number} used */
function tableTokens(used) {
  const count = tokens(used);
  return (count.length > 5 ? shortCount(used) : count).padStart(5);
}

/** Fixed slots: bar(5) tokens(5) percent(4) +output. @param {Agent} agent @param {Plan["context"]} mode @returns {Seg[]} */
function contextSegs(agent, mode) {
  if (agent.shared_with !== null) {
    const width = 10 + 6 * (Number(mode.meter) + Number(mode.delta));
    const pid = agent.shared_with.pid;
    const label = [`↳ shared ${pid}`, `↳ ${pid}`].find((text) => text.length <= width);
    return [seg(label ?? "↳ shared", "shade", `as:shared with ${pid}`)];
  }
  const { context_tokens: used, context_capacity: capacity, output_since_start: output } = agent.usage;
  const delta = output !== null && output > 0;
  /** @type {Seg[]} */
  const segs = [];
  if (used !== null && capacity !== null && capacity > 0) {
    if (mode.meter) segs.push(...meter(used / capacity, 5), blank(" "));
    segs.push(seg(tableTokens(used), "text"), seg(` ${contextShare(used, capacity, "cell").padStart(4)}`, "dim"));
  } else if (used !== null) {
    if (mode.meter) segs.push(seg("╌╌╌╌╌", "track", "drawn"), blank(" "));
    segs.push(seg(tableTokens(used), "text"), seg("    ?", "shade"));
  } else {
    const size = (mode.meter ? 6 : 0) + (delta && !mode.delta ? 4 : 5);
    segs.push(seg("—".padStart(size), "shade"));
    if (mode.delta && delta) segs.push(blank("     "));
  }
  if ((mode.delta || used === null) && delta) segs.push(seg(` +${shortCount(output)}`, "green"));
  return segs;
}

/**
 * What PROJECT says of a session. A worktree on a branch goes by the
 * repository it is of. Its `own` folder shows where the branch has no room,
 * and `always` where a session in another folder could look the same: the
 * browser cuts both, and does not say where.
 * @param {Table} table
 * @param {Agent} agent
 * @param {string} project
 * @param {string | null} home
 * @param {boolean} [dim]
 * @returns {{ segs: Seg[], own?: Own }}
 */
export function projectOf(table, agent, project, home, dim = false) {
  const path = (/** @type {string} */ folder) => seg(shortPath(folder, home), dim ? "dim" : "soft");
  const { branch, worktree_of: repository } = agent;
  if (branch === null) return { segs: [path(project)] };
  const segs = [path(repository ?? project), blank(" "), seg(clean(branch), dim ? "dim" : "purple")];
  if (repository === null) return { segs };
  return { segs, own: { path: path(project), always: table.needsOwnPath(repository, branch) } };
}

/**
 * One cell of an agent row, how it aligns, and the short form of CONTEXT and
 * LAST, the terminal's narrowest, with no meter, extra output slot or tool.
 * @param {Table} table
 * @param {Plan} plan
 * @param {TreeRow} row
 * @param {Column} column
 * @param {{ atMs: number, home: string | null, still: boolean }} at
 * @returns {Cell}
 */
function cellOf(table, plan, row, column, at) {
  const agent = /** @type {Agent} */ (table.snapshot.agents[row.index]);
  const shown = /** @type {Shown} */ (table.shown[row.index]);
  const dash = () => [seg("—", "shade")];
  // A stopped process recedes: its name, project and model turn dim.
  const stopped = shown === "suspended";
  const left = (/** @type {Seg[]} */ segs) => ({ align: /** @type {const} */ ("left"), segs });
  const right = (/** @type {Seg[]} */ segs) => ({ align: /** @type {const} */ ("right"), segs });
  switch (column) {
    case "state": {
      const { glyph, role } = SHOWN[shown];
      const label = stateLabel(shown, agent);
      // A reported row's hue blends toward the shade, which leaves a shade state as it is.
      const reported = agent.liveness === "reported" && role !== "shade";
      // Under reduced motion the spinner rests on its own glyph.
      const mark = shown === "working" && !at.still ? spinner(agent.row_id, at.atMs) : glyph;
      const italic = agent.liveness === "reported";
      const markSeg = reported ? seg(mark, role, "soft", "drawn") : seg(mark, role, "drawn");
      const word = (/** @type {string} */ text) => seg(text, role, ...(italic ? /** @type {const} */ (["italic"]) : []), ...(reported ? /** @type {const} */ (["soft"]) : []));
      const since = stateAge(shown, agent, at.atMs);
      return left([markSeg, word(` ${label}`), ...(since === null ? [] : [word(shortAge(since).padStart(8 - label.length + plan.stateAge))])]);
    }
    case "agent":
      return left(nameSegs(table, row));
    case "surface": {
      const surface = table.surface[row.index] ?? null;
      if (surface !== null) return left([seg(surface, stopped ? "dim" : "subtle")]);
      return left(row.depth === 0 ? dash() : []);
    }
    case "last": {
      /** @type {Seg[]} */
      const segs =
        agent.last_activity_ms === null
          ? [seg("—".padStart(plan.lastAge), "shade")]
          : [seg(age(at.atMs - agent.last_activity_ms).padStart(plan.lastAge), lastAgeRole(Math.max(at.atMs - agent.last_activity_ms, 0), table.silent[row.index] === true))];
      const did = didLast(agent);
      if (did === null) return left(segs);
      return { ...left([...segs, blank("  "), seg(did, shown === "working" ? "purple" : shown === "failed" ? "red" : "subtle")]), short: segs };
    }
    case "context": {
      const cell = left(contextSegs(agent, plan.context));
      if (!plan.context.meter && !plan.context.delta) return cell;
      return { ...cell, short: contextSegs(agent, { meter: false, delta: false }) };
    }
    case "model": {
      if (agent.model === null) return left(dash());
      const role = stopped ? "dim" : "accent";
      const segs = [seg(shortModel(agent.model), role)];
      const effort = shortEffort(agent.effort);
      if (effort !== null) segs.push(seg("·", "dim"), seg(effort, role));
      return left(segs);
    }
    case "cpu": {
      const owned = table.owned(row.index);
      if (owned.kind === "own") return right(owned.resource === null ? dash() : cpuSegs(owned.resource, agent.provider, plan.cpuDigits));
      if (owned.kind === "hosted") return left([seg(`↳ ${owned.host.pid}`, "dim", `as:in process ${owned.host.pid}`)]);
      return left([]);
    }
    case "project": {
      if (agent.project === null || row.depth !== 0) return left([]);
      return { align: "left", ...projectOf(table, agent, agent.project, at.home, stopped) };
    }
    case "mem": {
      const owned = table.owned(row.index);
      return right(owned.kind === "own" && owned.resource !== null ? [seg(bytes(owned.resource.rss_bytes), "soft")] : []);
    }
    case "up":
      return right(agent.started_at_ms === null ? dash() : [seg(age(at.atMs - agent.started_at_ms), "subtle")]);
    case "pid":
      return right(table.owned(row.index).kind === "own" ? [seg(String(agent.owner.pid), "faint")] : []);
  }
}

/** The group's title: the provider in bold, a named home in the same hue. @param {ReturnType<typeof providerOf>} provider @param {string} profile @returns {Seg[]} */
export function groupTitle(provider, profile) {
  const role = providerRole(provider.id);
  const title = isDefaultLabel(provider, profile) ? provider.title : `${provider.title} · ${clean(profile)}`;
  const at = title.indexOf(" · ");
  return at === -1
    ? [seg("▍", role, "drawn"), seg(title, role, "bold")]
    : [seg("▍", role, "drawn"), seg(title.slice(0, at), role, "bold"), seg(title.slice(at), role)];
}

/**
 * A shared host's numbers: CPU, memory and PID in the table's own columns,
 * and `host · 3 threads` before them (crates/ttam/src/ui/table/groups.rs, host_line).
 * @param {Table} table
 * @param {string} provider
 * @param {ProcessKey} host
 * @param {Plan} plan
 * @returns {HostParts}
 */
function hostParts(table, provider, host, plan) {
  const resource = table.resources.get(keyOf(host)) ?? null;
  return {
    label: [seg("host", "dim"), seg(` · ${plural(table.hostRoots.get(keyOf(host)) ?? 0, "thread", "threads")}`, "dim")],
    cpu: resource === null ? [seg("—", "shade")] : cpuSegs(resource, provider, plan.cpuDigits),
    ...(resource === null ? {} : { mem: [seg(bytes(resource.rss_bytes), "soft")] }),
    pid: [seg(String(host.pid), "faint")],
  };
}

/**
 * A line of the pane. A group's or a host's parts sit in the CPU, MEM and
 * PID columns, its title and label before them.
 * @typedef {{ label?: Seg[], cpu?: Seg[], mem?: Seg[], pid?: Seg[] }} HostParts
 * @typedef {{ align: "left" | "right", segs: Seg[], short?: Seg[], own?: Own }} Cell
 * @typedef {{ path: Seg, always: boolean }} Own A worktree's own folder, and whether it always shows.
 * @typedef {({ kind: "group", provider: string, key: string, title: Seg[], usage?: GroupUsage } & HostParts)
 *   | ({ kind: "host", provider: string, key: string } & HostParts)
 *   | { kind: "agent", provider: string, key: string, row_id: string, shown: Shown, found: boolean, cells: Partial<Record<Column, Cell>> }} RowView `found` where the row itself matches the filter.
 */

/**
 * The AGENTS pane of a snapshot: its columns, every row's cells, and what it
 * says without a row.
 * @param {Snapshot} snapshot
 * @param {{ providers: readonly ProviderInfo[], home: string | null, quiet_after_ms: number }} setup
 * @param {number} atMs
 * @param {boolean} [still] Whether a working row's spinner stays still.
 * @param {ReadonlyMap<string, GroupUsage>} [usages] What each home's group line says of its account (plan.js, groupUsages).
 * @param {string} [filter]
 */
export function agentsPane(snapshot, setup, atMs, still = false, usages = new Map(), filter = "") {
  const table = tableOf(snapshot, setup.providers, atMs, setup.quiet_after_ms, filter);
  const plan = planOf(table, atMs);
  const at = { atMs, home: setup.home, still };
  /** @type {RowView[]} */
  const rows = table.lines.map((line) => {
    if (line.kind === "agent") {
      const agent = /** @type {Agent} */ (snapshot.agents[line.row.index]);
      /** @type {Partial<Record<Column, Cell>>} */
      const cells = {};
      for (const column of plan.columns) cells[column] = cellOf(table, plan, line.row, column, at);
      const shown = /** @type {Shown} */ (table.shown[line.row.index]);
      return { kind: "agent", provider: agent.provider, key: `agent ${agent.row_id}`, row_id: agent.row_id, shown, found: table.found.has(line.row.index), cells };
    }
    if (line.kind === "host") {
      // Two homes can share a host: each group draws its own line for it.
      const key = `host ${JSON.stringify([line.home, keyOf(line.host)])}`;
      return { kind: "host", provider: line.provider, key, ...hostParts(table, line.provider, line.host, plan) };
    }
    const provider = providerOf(setup.providers, line.provider);
    const title = [...groupTitle(provider, line.profile), blank("   "), seg(plural(line.sessions, "session", "sessions"), "dim")];
    if (line.subagents > 0) title.push(seg(" · ", "dim"), seg(plural(line.subagents, "subagent", "subagents"), "dim"));
    const host = line.hosts[0];
    const key = `group ${JSON.stringify(line.home)}`;
    const usage = usages.get(line.home);
    return {
      kind: "group",
      provider: line.provider,
      key,
      title,
      ...(usage === undefined ? {} : { usage }),
      ...(host === undefined ? {} : hostParts(table, line.provider, host, plan)),
    };
  });
  const labels = setup.providers.map((p) => p.label);
  const named = labels.length < 2 ? labels.join("") : `${labels.slice(0, -1).join(", ")} or ${labels.at(-1)}`;
  const none = snapshot.agents.length === 0 ? `No ${named} session found.` : `No sessions match "${lineOf(filter)}".`;
  const parents = table.parentsOnly.size;
  return {
    table,
    plan,
    columns: plan.columns.map((id) => ({ id, ...HEADERS[id] })),
    rows,
    empty: rows.length === 0 ? none : null,
    /** How many rows the filter finds, and how many show where those belong. */
    found: !table.filtered ? null : `${table.found.size} of ${snapshot.agents.length}${parents === 0 ? "" : ` + ${plural(parents, "parent", "parents")}`}`,
  };
}
