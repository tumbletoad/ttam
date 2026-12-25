// The DOM writer against a stand-in document that records every write: rows
// keep their elements across answers, an unchanged cell stays where it is,
// and text only ever goes in as text.
import assert from "node:assert/strict";
import { test } from "node:test";
import { agentsPane } from "../agents.js";
import { topBar } from "../bar.js";
import { createDom } from "../dom.js";
import { read, readSetup, readSnapshotAnswer } from "../reader.js";
import { NOTHING } from "../selection.js";
import { detailsOf, present } from "../view.js";
import { SHOWN } from "../agents.js";
import { SETUP, START_MS, fixture, snapshotBody } from "./fakes.js";

/** `focused` is the document's active element. @typedef {{ writes: number, data: number, focused: Element | null }} Log */

/** An element with only what the page may touch; anything else is undefined, and fails. */
class Element {
  // Keep the paths back to the parent and the focused element out of failure reports.
  /** @type {Log} */
  #log;
  /** @type {Element | null} */
  #parent = null;

  /** @param {string} tag @param {Log} log */
  constructor(tag, log) {
    this.tag = tag;
    this.#log = log;
    this.className = "";
    this.title = "";
    this.hidden = false;
    /** @type {Record<string, string>} */
    this.style = {};
    /** @type {Record<string, string | undefined>} */
    this.dataset = new Proxy(
      {},
      {
        set(target, name, value) {
          log.data += 1;
          return Reflect.set(target, name, value);
        },
        deleteProperty(target, name) {
          log.data += 1;
          return Reflect.deleteProperty(target, name);
        },
      },
    );
    /** @type {Record<string, string>} */
    this.attributes = {};
    /** @type {Element[]} */
    this.children = [];
    this.text = "";
  }
  get firstChild() {
    return this.children[0] ?? null;
  }
  get nextSibling() {
    return this.#parent?.children[this.#parent.children.indexOf(this) + 1] ?? null;
  }
  /** Whether the element hangs under `root`. @param {Element} root */
  under(root) {
    for (let node = this.#parent; node !== null; node = node.#parent) if (node === root) return true;
    return false;
  }
  /** @param {Element | null} other */
  contains(other) {
    return other !== null && (other === this || other.under(this));
  }
  focus() {
    this.#log.focused = this;
  }
  remove() {
    if (this.#parent === null) return;
    // A browser drops the focus of an element taken out of the document,
    // also when it is put back at once.
    if (this.contains(this.#log.focused)) this.#log.focused = null;
    this.#log.writes += 1;
    this.#parent.children.splice(this.#parent.children.indexOf(this), 1);
    this.#parent = null;
  }
  /** @param {Element} node @param {Element | null} before */
  insertBefore(node, before) {
    assert.ok(node instanceof Element, "an element, never a string of markup");
    node.remove();
    this.#log.writes += 1;
    const at = before === null ? this.children.length : this.children.indexOf(before);
    assert.ok(at >= 0, "the reference is a child");
    this.children.splice(at, 0, node);
    node.#parent = this;
  }
  get textContent() {
    return this.children.length > 0 ? this.children.map((child) => child.textContent).join("") : this.text;
  }
  set textContent(text) {
    this.#log.writes += 1;
    for (const child of this.children) child.#parent = null;
    this.children = [];
    this.text = text;
  }
  /** @param {string} name @param {string} value */
  setAttribute(name, value) {
    assert.ok(["role", "aria-hidden", "aria-label", "aria-expanded", "aria-colindex", "aria-colspan", "aria-selected", "aria-sort", "tabindex", "scope", "colspan"].includes(name), name);
    this.attributes[name] = value;
  }
  /** @param {string} name */
  removeAttribute(name) {
    delete this.attributes[name];
  }
  /** @param {string} name */
  getAttribute(name) {
    return this.attributes[name] ?? null;
  }
  /** @param {...Element} nodes */
  append(...nodes) {
    for (const node of nodes) this.insertBefore(node, null);
  }
  /** @param {...Element} nodes */
  replaceChildren(...nodes) {
    this.#log.writes += 1;
    for (const node of nodes) assert.ok(node instanceof Element, "an element, never a string of markup");
    for (const child of this.children) child.#parent = null;
    for (const node of nodes) {
      node.remove();
      node.#parent = this;
    }
    this.children = nodes;
  }
}

const PLACES = ["barLeft", "barRight", "agents", "pane", "planPane", "plan", "detailsPane", "detailsTitle", "details", "endActions", "endOpen", "endForce", "eventsPane", "eventsTitle", "events", "timelinePane", "timelineTitle", "timeline", "timelineLegend", "pausesPane", "pausesTitle", "pausesHead", "pauses", "projectsPane", "projectsTitle", "projectsHead", "projects", "resourcesPane", "resourcesTitle", "resourcesHead", "resources", "helpersPane", "helpersTitle", "helpers", "coveragePane", "coverageTitle", "coverage", "helpPane", "helpTitle", "help"];

/** A page of the demo, each snapshot changed by `change`. @param {(snapshot: any) => void} [change] */
function page(change = () => {}) {
  /** @type {Log} */
  const log = { writes: 0, data: 0, focused: null };
  const doc = {
    createElement: (/** @type {string} */ tag) => new Element(tag, log),
    get activeElement() {
      return log.focused;
    },
  };
  /** @type {Record<string, Element>} */
  const at = Object.fromEntries(PLACES.map((name) => [name, new Element("div", log)]));
  const dom = createDom(/** @type {any} */ (doc), /** @type {any} */ (at));
  const setup = readSetup(SETUP);
  assert.ok(setup.ok);
  /** @param {number} now @param {number} [generation] @param {import("../selection.js").Selection} [selection] @param {ReadonlySet<string>} [open] @param {Partial<import("../view.js").Orders>} [order] @param {string | null} [project] @param {string | null} [host] @param {string} [filter] */
  const show = (now, generation = 1, selection = NOTHING, open = new Set(), order = {}, project = null, host = null, filter = "") => {
    const body = JSON.parse(snapshotBody({ captured_at_ms: START_MS, generation }));
    change(body.snapshot);
    const line = readSnapshotAnswer(JSON.stringify(body));
    assert.ok(line.ok);
    dom.render(present({ state: "live", line: line.value, setup: setup.value, now_ms: now }, () => 0, selection, false, { timeline: true, pauses: true, resources: true, projects: true, project, host, filter, order: { projects: "worked", resources: "cpu", ...order } }), selection, open);
  };
  const blank = () => dom.render(present({ state: "connecting", line: null, setup: setup.value, now_ms: START_MS }, () => 0), NOTHING);
  return { log, at: /** @type {Record<string, Element>} */ (at), show, blank, dom, setup: setup.value };
}

/** The rows of the table by their row id. @param {Element} agents */
const byRowId = (agents) => new Map(agents.children.filter((row) => row.dataset["rowId"] !== undefined).map((row) => [row.dataset["rowId"], row]));

/** A row's cell in a column. @param {Element | undefined} row @param {string} column */
const cellIn = (row, column) => row?.children.find((cell) => cell.className.split(" ").includes(`c-${column}`));
/** A cell's parts in its whole form. @param {Element | undefined} cell */
const partsOf = (cell) => (cell?.children[0]?.className === "full" ? cell.children[0].children : cell?.children ?? []);
/** A group's or a host's title cell's part by its class. @param {Element | undefined} row @param {string} part */
const partIn = (row, part) => row?.children[0]?.children.find((node) => node.className === part);
/** What a wide table shows of `node`: without the short forms, a host's PID in its label and what only a screen reader gets. @param {Element | undefined} node @returns {string} */
const wide = (node) => (node === undefined || ["short", "l-pid", "visually-hidden"].includes(node.className) ? "" : node.children.length > 0 ? node.children.map(wide).join("") : node.textContent);
/** What a screen reader says of `node` in a wide table. @param {Element | undefined} node @returns {string} */
const heard = (node) =>
  node === undefined || node.className === "short" || node.attributes["aria-hidden"] === "true" ? "" : node.children.length > 0 ? node.children.map(heard).join(" ").replace(/\s+/gu, " ").trim() : node.textContent;

// Rows that look the same can still be replacements that lost the selection.
/** @param {Element[]} actual @param {(Element | undefined)[]} expected */
function sameElements(actual, expected) {
  assert.equal(actual.length, expected.length, "number of elements");
  for (const [index, node] of expected.entries()) {
    assert.ok(actual[index] === node, `same element at index ${index}`);
  }
}

test("a row keeps its element across answers, and a cell is written again only when it changed", () => {
  const { log, at, show } = page();
  // A second in: at the demo's own instant each reset is on a minute's edge.
  show(START_MS + 1000);
  const first = byRowId(at.agents);
  assert.equal(first.size, JSON.parse(snapshotBody({ captured_at_ms: START_MS })).snapshot.agents.length);
  const cells = new Map([...first].map(([id, row]) => [id, [...row.children]]));
  const lines = [...at.agents.children];
  // 200 ms on, only a working row's spinner has moved.
  const before = log.writes;
  show(START_MS + 1200, 2);
  const second = byRowId(at.agents);
  for (const [id, row] of first) assert.ok(second.get(id) === row, id);
  sameElements(at.agents.children, lines);
  for (const [id, row] of second) {
    const changed = row.children.filter((cell, index) => cell !== cells.get(id)?.[index]);
    const expected = row.dataset["state"] === "working" ? ["cell c-state a-left"] : [];
    assert.deepEqual(changed.map((cell) => cell.className), expected, id);
  }
  assert.ok(log.writes - before < 50, `${log.writes - before} writes`);
});

test("a worktree goes by its repository, and by its own folder where another session's could look the same", () => {
  const tree = { project: "/home/demo/.t3/worktrees/portal/rapid-cedar", worktree_of: "/home/demo/Projects/portal", branch: "feature/web/checkout" };
  /** @param {string} path */
  const windows = (path) => path.replace("/home/demo", "C:/Users/demo").replaceAll("/", "\\");
  const onWindows = { ...tree, project: windows(tree.project), worktree_of: windows(tree.worktree_of) };
  /** @type {[string, boolean, any, any?][]} */
  const cases = [
    ["alone", false, {}],
    ["the main checkout on a branch that starts otherwise", false, { project: tree.worktree_of, branch: "main" }],
    ["the main checkout on no branch", false, { project: tree.worktree_of }],
    ["a second session in it", false, tree],
    ["another worktree on a branch that starts otherwise", false, { ...tree, project: "/home/demo/.t3/worktrees/portal/gentle-moose", branch: "fix/web" }],
    ["another worktree on a branch that starts alike", true, { ...tree, project: "/home/demo/.t3/worktrees/portal/gentle-moose", branch: "feature/wide" }],
    ["a repository that ends alike", true, { project: "/srv/old/projects/portal", branch: "feature/web/summary" }],
    ["a worktree of another repository whose own folder ends alike", true, { ...tree, project: "/home/demo/.codex/worktrees/a823/projects/portal", worktree_of: "/home/demo/Dev/api" }],
    ["the main checkout with the drive in the other case", true, { project: onWindows.worktree_of.replace("C:", "c:"), branch: "feature/web/summary" }, onWindows],
    ["a second session in it with the drive in the other case", false, { ...onWindows, project: onWindows.project.replace("C:", "c:") }, onWindows],
  ];
  for (const [what, always, other, one = tree] of cases) {
    const { at, show } = page((s) => {
      const session = (/** @type {string} */ id) => s.agents.find((/** @type {any} */ agent) => agent.row_id === id);
      Object.assign(session("claude-ttam-ui"), one);
      Object.assign(session("claude-notes"), other);
    });
    show(START_MS);
    const shown = (/** @type {string} */ path) => path.replace("/home/demo", "~");
    const [own, repository, branch] = [shown(one.project), shown(one.worktree_of), ` ${one.branch}`];
    const folders = always ? [["path", own]] : [["path own", own], ["path", repository]];
    const cell = cellIn(byRowId(at.agents).get("claude-ttam-ui"), "project");
    const pause = at.pauses.children.find((row) => row.children[3]?.textContent === "ttam-ui")?.children[7];
    for (const [node, title] of [[cell, cell?.title], [pause?.children[0], pause?.title]]) {
      assert.deepEqual(node?.children.map((part) => [part.className, part.textContent]), [...folders, ["branch", branch]], what);
      assert.equal(title, `${repository}${branch}  ${own}`);
    }
    const process = at.resources.children.find((row) => row.children[5]?.textContent === "41230")?.children[8];
    const session = "ttam-ui · T3 Code · ";
    assert.deepEqual([process?.textContent, process?.title], [`${session}${always ? own : repository}${branch}`, `${session}${repository}${branch}  ${own}`], what);
    // PAUSES cuts a folder for its branch only where it needs both.
    assert.equal(pause?.children[0]?.className, always ? "c-project whole" : "c-project", what);
  }
});

test("a cell that says the same stays the same attached element across a tick, so a selection in it holds", () => {
  const { log, at, show } = page();
  show(START_MS + 1000);
  const row = byRowId(at.agents).get("claude-ttam-ui");
  const name = cellIn(row, "agent");
  assert.ok(row !== undefined && name !== undefined && row.dataset["state"] === "working");
  const data = log.data;
  // 200 ms on, the row's spinner has moved and its name has not.
  show(START_MS + 1200, 2);
  assert.ok(cellIn(row, "agent") === name, "a tick keeps the name cell");
  assert.ok(name.under(at.agents), "the cell never left the table");
  assert.equal(log.data, data, "no data attribute is written again with the same value");
});

test("a row with the keyboard's focus keeps it when a refresh moves it", () => {
  // The second refresh starts claude-notes before every other Claude Code
  // session, so it moves up past them.
  let early = false;
  const { log, at, show } = page((snapshot) => {
    if (early) snapshot.agents.find((/** @type {any} */ a) => a.row_id === "claude-notes").started_at_ms = 1_794_200_000_000;
  });
  show(START_MS + 1000);
  const order = () => [...byRowId(at.agents).keys()];
  const before = order();
  const notes = byRowId(at.agents).get("claude-notes");
  assert.ok(notes !== undefined);
  notes.focus();
  early = true;
  show(START_MS + 2000, 2);
  assert.notDeepEqual(order(), before, "the refresh moved rows");
  assert.equal(order()[0], "claude-notes");
  assert.ok(byRowId(at.agents).get("claude-notes") === notes, "sorting keeps the row");
  assert.ok(log.focused === notes, "sorting keeps focus");
  assert.deepEqual(order().toSorted(), before.toSorted());
});

test("the table reads as the terminal's: header, group lines and rows in order", () => {
  const { at, show } = page();
  show(START_MS);
  const rows = at.agents.children;
  assert.equal(rows[0]?.attributes["role"], "row");
  assert.deepEqual(
    rows[0]?.children.map(wide),
    ["STATE", "SURFACE", "AGENT", "PROJECT", "MODEL", "CONTEXT", "LAST ACTIVITY", "UP", "CPU", "MEM", "PID"],
  );
  assert.equal(rows[1]?.className, "group");
  assert.equal(wide(partIn(rows[1], "title")), "▍CLAUDE CODE   5 sessions · 3 subagents");
  // After the heading, the account's main limit, its share and reset, and the reading's state.
  assert.equal(wide(partIn(rows[1], "usage")), "week 36% 2d18h  ● 0m");
  const work = rows.find((row) => row.className === "group" && row.dataset["provider"] === "codex" && row.textContent.includes("codex-work"));
  assert.equal(wide(partIn(work, "usage")), "week 71% 4d  ○ cached 3h00");
  // The PID column holds the host's PID.
  assert.equal(wide(partIn(work, "label")), "host · 3 threads");
  assert.deepEqual(
    work?.children.slice(1).map((cell) => [cell.className, cell.textContent]),
    [
      ["cell c-cpu a-right", "  ▁▁▂▁▁  1.2"],
      ["cell c-mem a-right", "340M"],
      ["cell c-pid a-right", "7700"],
    ],
  );
  const scout = byRowId(at.agents).get("claude-ttam-ui-scout");
  assert.equal(wide(cellIn(scout, "agent")), "   └─ scout · scan fixtures");
  assert.equal(cellIn(scout, "agent")?.title, "scout · scan fixtures");
  const role = scout?.children[0]?.children[1];
  assert.deepEqual([role?.className, role?.textContent], ["r-green italic soft", " working"]);
  const spark = cellIn(byRowId(at.agents).get("claude-ttam-ui"), "cpu")?.children[0];
  assert.deepEqual([spark?.className.split(" ")[0], spark?.dataset["provider"]], ["r-provider", "claude"]);
});

test("a group's heading carries its whole text as its title, and its host label follows the host's PID", () => {
  let pid = 7700;
  const { at, show } = page((snapshot) => Object.assign(snapshot, JSON.parse(JSON.stringify(snapshot).replaceAll('"pid":7700', `"pid":${pid}`))));
  const heading = () => at.agents.children.find((row) => row.className === "group" && row.textContent.includes("codex-work"))?.children[0];
  show(START_MS);
  assert.equal(heading()?.title, "CODEX · codex-work   4 sessions · 1 subagent  week 71% 4d  ○ cached 3h00  host 7700 · 3 threads");
  pid = 8800;
  show(START_MS);
  assert.equal(heading()?.children.find((part) => part.className === "label")?.children[1]?.textContent, " 8800");
  assert.equal(heading()?.title, "CODEX · codex-work   4 sessions · 1 subagent  week 71% 4d  ○ cached 3h00  host 8800 · 3 threads");
});

test("an unknown value's mark is spoken as unknown, and a drawn meter is not spoken", () => {
  const { at, show } = page();
  show(START_MS);
  const rows = byRowId(at.agents);
  const unknown = partsOf(cellIn(rows.get("codex-work-migration"), "context"))[0];
  assert.deepEqual(
    unknown?.children.map((c) => [c.className, c.attributes["aria-hidden"], c.textContent]),
    [
      ["drawn", "true", "          —"],
      ["visually-hidden", undefined, "unknown"],
    ],
  );
  const share = partsOf(cellIn(rows.get("codex-personal-garden"), "context"));
  assert.deepEqual(
    share?.map((c) => [c.attributes["aria-hidden"], c.textContent]),
    [
      ["true", "╌╌╌╌╌"],
      [undefined, " "],
      [undefined, "  80k"],
      [undefined, "    ?unknown"],
    ],
  );
  const meter = partsOf(cellIn(rows.get("claude-dev-72"), "context")).slice(0, 2);
  assert.deepEqual(
    meter?.map((c) => c.attributes["aria-hidden"]),
    ["true", "true"],
  );
});

test("a screen reader hears what a sign stands for, and no sign that a word follows", () => {
  const { at, show } = page((snapshot) => {
    for (const agent of snapshot.agents) {
      if (agent.row_id === "codex-work-migration") agent.activity = "unknown";
      if (agent.row_id === "claude-ttam-ui-scout") agent.timeline = [{ activity: "waiting", since_ms: START_MS - 600_000, waiting_for: null }, { activity: "working", since_ms: START_MS - 60_000, waiting_for: null }];
    }
    for (const account of snapshot.account_usage) if (account.provider === "antigravity") account.status.refreshing = true;
    const claude = snapshot.account_usage.find((account) => account.provider === "claude");
    if (claude !== undefined) for (const limit of claude.windows) limit.observed_at_ms = (claude.observed_at_ms ?? 0) - 600_000;
  });
  show(START_MS);
  const rows = byRowId(at.agents);
  const said = (/** @type {string} */ id, /** @type {string} */ column) => heard(cellIn(rows.get(id), column));
  assert.equal(said("claude-ttam-ui", "state"), "working 26m");
  assert.equal(said("codex-work-migration", "state"), "unknown");
  assert.equal(said("claude-ttam-ui-scout", "state"), "working 4m");
  assert.equal(said("claude-ttam-ui", "agent"), "ttam-ui");
  assert.equal(said("claude-ttam-ui-scout", "agent"), "subagent scout · scan fixtures");
  assert.equal(said("codex-work-migration", "cpu"), "in process 7700");
  assert.equal(said("claude-dev-72-reader", "context"), "shared with 3812");
  const usage = (/** @type {string} */ title) => heard(partIn(at.agents.children.find((row) => row.className === "group" && row.textContent.includes(title)), "usage"));
  assert.equal(usage("CODEX · codex-personal"), "reached week 100% 5d15h live 1m");
  assert.equal(usage("codex-work"), "week 71% 4d cached 3h00");
  assert.match(usage("ANTIGRAVITY"), / asking live 0m$/);
  const limit = at.plan.children[0]?.children[1]?.children[0];
  assert.equal(heard(limit), "read earlier");
  assert.equal(cellIn(rows.get("claude-ttam-ui-scout"), "agent")?.children[0]?.className, "r-track");
  assert.match(heard(at.events.children[0]), /^\d+\w+ [^▲▼◆◇✗‖]+$/u);
  assert.match(heard(at.helpers.children[0]), /^Codex app server /);
  const pauses = at.pauses.children.map((row) => heard(row.children[3]));
  assert.ok(pauses.includes("subagent scan fixtures"), String(pauses));
});

test("a screen reader hears the top bar and an open account without their signs", () => {
  const { at, show } = page((snapshot) => {
    const [one, two] = snapshot.account_usage.filter((account) => account.provider === "codex");
    assert.ok(one !== undefined && two !== undefined);
    one.same_account = two.same_account = "one";
    two.status.refreshing = true;
    two.status.limited = "credits_used";
    two.status.limit_from_window = false;
  });
  const top = () => [at.barLeft.children[0], at.barRight.children.at(-1)].map(heard);
  show(START_MS);
  assert.equal(top()[0], "Agent Monitor");
  const block = at.plan.children[1];
  show(START_MS, 1, NOTHING, new Set([block?.dataset["block"] ?? ""]));
  const lines = block?.children.at(-1)?.children.map(heard) ?? [];
  assert.deepEqual(lines.slice(1, 3), ["status asking live · limited: weekly limit", "account limited: credits used"]);
  const usage = at.agents.children.find((row) => row.className === "group" && row.textContent.includes("codex-personal"));
  assert.match(heard(partIn(usage, "usage")), / limited: account /);
  const homes = lines.findIndex((text) => text.startsWith("homes "));
  assert.deepEqual(lines.slice(homes, homes + 2).map((text) => text.split(" · ").slice(0, 2)), [["homes codex-work", "cached"], ["codex-personal", "live"]]);
  show(START_MS + 600_000);
  assert.equal(top()[1], "stale 10m");
  show(START_MS, 0);
  assert.equal(top()[1], "collecting…");
});

test("a session named like a meter is read, while drawn runs are not", () => {
  const { at, show } = page((snapshot) => {
    for (const agent of snapshot.agents) if (agent.row_id === "claude-ttam-ui-explore") agent.name = "━━";
  });
  show(START_MS);
  assert.deepEqual(
    cellIn(byRowId(at.agents).get("claude-ttam-ui-explore"), "agent")?.children.map((part) => [part.textContent, part.attributes["aria-hidden"]]),
    [
      ["└─ subagent", undefined],
      ["Explore", undefined],
      [" · ", undefined],
      ["━━", undefined],
    ],
  );
  const title = at.agents.children.find((row) => row.className === "group")?.children[0]?.children[0];
  assert.deepEqual(
    title?.children.map((part) => [part.textContent, part.attributes["aria-hidden"]]),
    [
      ["▍", "true"],
      ["CLAUDE CODE", undefined],
      ["   ", undefined],
      ["5 sessions", undefined],
      [" · ", undefined],
      ["3 subagents", undefined],
    ],
  );
  const rule = at.barLeft.children.find((item) => item.dataset["key"] === "rule")?.children[0];
  assert.equal(rule?.attributes["aria-hidden"], "true");
});

test("every cell names the column a screen reader reads it under, a shared host's numbers too, also when SURFACE goes", () => {
  let surfaces = true;
  const { at, show } = page((snapshot) => {
    if (!surfaces) for (const agent of snapshot.agents) agent.surface = null;
  });
  for (const generation of [1, 2]) {
    show(START_MS, generation);
    const [head, ...lines] = at.agents.children;
    assert.ok(head !== undefined);
    assert.equal(head.textContent.includes("SURFACE"), surfaces);
    /** The header a cell's position names. @param {Element | undefined} cell */
    const header = (cell) => head.children.find((h) => h.attributes["aria-colindex"] === cell?.attributes["aria-colindex"]);
    const work = lines.find((row) => row.className === "group" && row.textContent.includes("codex-work"));
    const [title, ...numbers] = work?.children ?? [];
    assert.deepEqual(
      numbers.map((cell) => header(cell)?.textContent),
      ["CPU", "MEM", "PID"],
    );
    assert.deepEqual([title?.attributes["aria-colindex"], title?.attributes["aria-colspan"]], ["1", String(head.children.findIndex((h) => h.textContent === "CPU"))]);
    for (const row of lines.filter((line) => line.dataset["rowId"] !== undefined)) {
      for (const cell of row.children) assert.equal(header(cell)?.className, cell.className.replace(/ a-\w+$/u, header(cell)?.className.match(/ a-\w+$/u)?.[0] ?? ""), cell.className);
    }
    surfaces = false;
  }
});

test("a cell with a short form holds both, for app.css to show one by the table's width; a host's label holds its PID", () => {
  const { at, show } = page();
  show(START_MS);
  /** @param {Element | undefined} node */
  const forms = (node) => node?.children.map((part) => [part.className, part.textContent]);
  const head = at.agents.children[0];
  assert.deepEqual(forms(head?.children.find((cell) => cell.className.includes("c-last "))), [
    ["full", "LAST ACTIVITY"],
    ["short", "LAST"],
  ]);
  // A phone keeps CONTEXT's figures and LAST's age.
  const row = byRowId(at.agents).get("claude-dev-72");
  assert.deepEqual(forms(cellIn(row, "context")), [
    ["full", "━━━━━  646k  65%"],
    ["short", " 646k  65%"],
  ]);
  assert.deepEqual(forms(cellIn(row, "last")), [
    ["full", " 12h  Bash"],
    ["short", " 12h"],
  ]);
  // STATE's word is a part of its own, which a very narrow table hides from sight alone.
  assert.deepEqual(forms(cellIn(row, "state")), [
    ["r-dim drawn", "○"],
    ["r-dim", " idle"],
  ]);
  const work = at.agents.children.find((line) => line.className === "group" && line.textContent.includes("codex-work"));
  assert.deepEqual(forms(partIn(work, "label")), [
    ["r-dim", "host"],
    ["l-pid", " 7700"],
    ["r-dim", " · 3 threads"],
  ]);
  const lone = page((snapshot) => {
    snapshot.agents = snapshot.agents.filter((/** @type {any} */ a) => a.row_id === "claude-notes");
    Object.assign(snapshot.agents[0], { surface: null, project: null, model: null, last_activity_ms: null, last_tool: null, started_at_ms: null });
    snapshot.agents[0].usage.context_tokens = null;
    snapshot.resources = [];
  });
  lone.show(START_MS);
  assert.equal(lone.at.agents.children[0]?.textContent, "STATEAGENTPID", "a column no value fills takes no room");
});

test("the bar holds the terminal's items, and the pane shows only with a snapshot", () => {
  const { at, show, blank } = page();
  blank();
  assert.equal(at.pane.hidden, true);
  assert.equal(at.barLeft.children.length, 0);
  assert.ok([at.planPane, at.eventsPane, at.helpersPane, at.coveragePane].every((pane) => pane.hidden));
  show(START_MS);
  assert.equal(at.pane.hidden, false);
  assert.deepEqual(
    at.barLeft.children.map((item) => item.dataset["key"]),
    ["title", "agents", "working", "waiting", "shell", "failed", "idle", "suspended", "quiet", "unknown", "subagents", "rule", "cpu", "mem", "load"],
  );
  assert.equal(at.barRight.textContent, "demo-host● 08:30:00");
  assert.equal(at.pane.dataset["stale"], undefined);
  show(START_MS + 4000);
  assert.equal(at.barRight.textContent, "demo-host● stale 4s");
  assert.equal(at.pane.dataset["stale"], "");
});

/** @type {any} */
const CELLS = JSON.parse(fixture("crates/ttam/tests/fixtures/web/cells.json"));

// The terminal's lines as the page draws them, not only as agents.js lists
// them: two lines with one key would draw once.
for (const at of CELLS.cases) {
  test(`the table draws the terminal's lines, in its order: ${at.name}`, () => {
    const { at: drawn, dom, setup } = page();
    const value = at.snapshot.endsWith(".json") ? JSON.parse(fixture(`tests/fixtures/${at.snapshot}`)) : CELLS.snapshots[at.snapshot];
    const snapshot = read("Snapshot", value);
    assert.ok(snapshot.ok);
    const shown = { ...setup, home: at.home, quiet_after_ms: at.quiet_after_ms };
    // Drawn before the filter, a row keeps its element and nothing else.
    const draw = (/** @type {string} */ filter) => {
      const pane = agentsPane(snapshot.value, shown, at.now_ms, false, undefined, filter);
      const ids = pane.rows.flatMap((row) => (row.kind === "agent" && row.found ? [row.row_id] : []));
      const text = { version: "", state: /** @type {const} */ ("live"), status: "", captured: "", bar: topBar(pane.table, shown, at.now_ms, () => 0), pane, plan: null, details: null, events: null, timeline: null, pauses: null, projects: null, resources: null, helpers: null, coverage: null, ids, stale: false };
      dom.render(text, NOTHING);
    };
    draw("");
    draw(at.filter);
    const lines = drawn.agents.children.slice(1).filter((row) => row.className !== "empty");
    assert.deepEqual(
      lines.map((row) => [row.className, row.dataset["rowId"] ?? null, row.children.map((cell) => cell.className.split(" ")[1])]),
      at.rows.map((/** @type {any} */ row) => [
        row.kind,
        // A parent of a match is not one to choose.
        row.parent_only === true ? null : row.row_id ?? null,
        row.kind === "agent" ? at.columns.filter((/** @type {any} */ c) => c.id in row.cells).map((/** @type {any} */ c) => `c-${c.id}`) : ["c-title", ...["cpu", "mem", "pid"].filter((id) => row[id] !== undefined).map((id) => `c-${id}`)],
      ]),
    );
    for (const row of lines) {
      const choosable = row.dataset["rowId"] !== undefined;
      assert.deepEqual(["tabindex" in row.attributes, "aria-selected" in row.attributes], [choosable, choosable]);
    }
  });
}

test("a chosen row is marked, Tab lands on it, and DETAILS shows it until it is no longer chosen", () => {
  const { at, show } = page();
  show(START_MS);
  assert.equal(at.detailsPane.hidden, true);
  const rows = byRowId(at.agents);
  assert.equal(rows.get("claude-dev-72")?.attributes["tabindex"], "0", "with nothing chosen Tab lands on the first row");
  assert.ok([...rows.values()].every((row) => row.attributes["aria-selected"] === "false"));
  const chosen = { focus: "codex-work-bluetooth", chosen: "codex-work-bluetooth" };
  show(START_MS, 1, chosen);
  const row = byRowId(at.agents).get("codex-work-bluetooth");
  assert.ok(row === rows.get("codex-work-bluetooth"), "choosing keeps the row's element");
  assert.deepEqual([row?.attributes["aria-selected"], row?.attributes["tabindex"], row?.dataset["chosen"]], ["true", "0", ""]);
  assert.equal(rows.get("claude-dev-72")?.attributes["tabindex"], "-1");
  assert.equal(at.detailsPane.hidden, false);
  assert.equal(at.detailsTitle.textContent, "DETAILS · Debug Bluetooth pairing");
  assert.deepEqual(
    at.details.children.map((section) => section.children[0]?.textContent),
    ["IDENTITY", "ACTIVITY", "RESOURCES AND USAGE", "LAST HOUR"],
  );
  const pid = at.details.children[0]?.children[1]?.children.find((field) => field.children[0]?.textContent === "pid");
  assert.equal(pid?.children[1]?.textContent, "7700 · shared by 3 threads · cannot end");
  show(START_MS, 1, { focus: "codex-work-bluetooth", chosen: null });
  assert.equal(at.detailsPane.hidden, true);
  assert.equal(byRowId(at.agents).get("codex-work-bluetooth")?.dataset["chosen"], undefined);
});

test("moving between refreshes keeps a single Tab stop and shows the chosen session's actions", () => {
  const { dom, at, setup } = page();
  const body = JSON.parse(snapshotBody({ captured_at_ms: START_MS }));
  const [yes, no, third] = body.snapshot.agents;
  yes.actions = ["end"];
  no.actions = [];
  const line = readSnapshotAnswer(JSON.stringify(body));
  assert.ok(line.ok);
  /** @type {import("../client.js").View} */
  const view = { state: "live", actions: true, line: line.value, setup: { ...setup, graceful: true }, now_ms: START_MS };
  const text = present(view, () => 0);
  assert.ok(text.pane);
  const { table } = text.pane;
  dom.render(text, NOTHING);
  const rows = byRowId(at.agents);
  let before = NOTHING;
  /** @param {string} focus @param {string | null} chosen */
  function move(focus, chosen) {
    const next = { focus, chosen };
    dom.select(before, next, text.ids, detailsOf(view, table, chosen));
    before = next;
    for (const [id, row] of rows) {
      assert.equal(row.attributes["tabindex"], id === focus ? "0" : "-1");
      assert.equal(row.attributes["aria-selected"], String(id === chosen));
      assert.equal(row.dataset["chosen"] !== undefined, id === chosen);
    }
  }
  move(yes.row_id, yes.row_id);
  move(no.row_id, yes.row_id);
  assert.equal(at.endForce.hidden, false);
  move(third.row_id, no.row_id);
  assert.equal(at.endOpen.textContent, "Check if TTAM can end it…");
  assert.equal(at.endForce.hidden, true);
  move(yes.row_id, null);
  assert.equal(at.detailsPane.hidden, true);
});

test("when Force goes away, focus follows it to the remaining check only if Force had focus", () => {
  const { dom, at, log, setup } = page();
  const chosen = { focus: "claude-ttam-ui", chosen: "claude-ttam-ui" };
  const show = (eligible = true, graceful = true) => {
    const body = JSON.parse(snapshotBody({ captured_at_ms: START_MS }));
    const agent = body.snapshot.agents.find((/** @type {any} */ a) => a.row_id === chosen.chosen);
    agent.actions = eligible ? ["end"] : [];
    const line = readSnapshotAnswer(JSON.stringify(body));
    assert.ok(line.ok);
    const text = present({ state: "live", actions: true, line: line.value, setup: { ...setup, graceful }, now_ms: START_MS }, () => 0, chosen);
    dom.render(text, chosen);
  };
  show();
  assert.equal(at.endActions.hidden, false);
  assert.equal(at.endOpen.textContent, "End session…");
  assert.equal(at.endForce.hidden, false);
  at.endForce.focus();
  show(false);
  assert.equal(at.endOpen.textContent, "Check if TTAM can end it…");
  assert.equal(at.endForce.hidden, true);
  assert.ok(log.focused === at.endOpen);
  show();
  at.detailsTitle.focus();
  show(false);
  assert.ok(log.focused === at.detailsTitle);
  show(true, false);
  assert.equal(at.endOpen.textContent, "End session…");
  assert.equal(at.endForce.hidden, true);
});

/** Each PLAN block's lines as they show, without what only a screen reader says. @param {Element} plan */
function blocksOf(plan) {
  const shown = (/** @type {Element} */ node) => (node.className === "visually-hidden" ? "" : node.children.length > 0 ? node.children.map(shown).join("") : node.textContent);
  return plan.children.map((block) => block.children.map(shown));
}

test("PLAN shows a block per account, each closed until it is opened", () => {
  const { at, show } = page();
  show(START_MS);
  assert.equal(at.planPane.hidden, false);
  assert.equal(at.plan.children.length, 4);
  assert.deepEqual(blocksOf(at.plan)[2], [
    "▍codex-personal  Plus  ● 1m ▸",
    "  5h ╌╌╌╌╌╌╌╌╌╌    —      ",
    "✗ week ━━━━━━━━━━ 100% 5d15h",
    "credits 1,200",
  ]);
  assert.equal(blocksOf(at.plan)[1]?.[2], "  week out in 1d1h ━━━━∣━━━━━  71% 4d   ");
  // Each block's head is its button, which names its account and state in
  // words and says that it is closed; each mark says what it means.
  const heads = at.plan.children.map((block) => block.children[0]);
  assert.ok(heads.every((head) => head?.tag === "button"));
  assert.deepEqual(
    heads.map((head) => [head?.getAttribute("aria-label"), head?.getAttribute("aria-expanded")]),
    [
      ["Claude Code, Max 20x: live, read 0m ago", "false"],
      ["codex-work, Business: cached, read 3h00 ago", "false"],
      ["codex-personal, Plus: live, read 1m ago", "false"],
      ["Antigravity: live, read 0m ago", "false"],
    ],
  );
  const reached = at.plan.children[2]?.children[2]?.children[0];
  assert.deepEqual(reached?.children.map((part) => part.textContent), ["✗ ", "reached"]);
});

test("an open block shows the terminal's usage details of its account, and its head keeps the focus while it opens, ticks and closes", () => {
  const { at, show, log } = page();
  show(START_MS);
  const block = /** @type {Element} */ (at.plan.children[2]);
  const key = block.dataset["block"] ?? "";
  const head = /** @type {Element} */ (block.children[0]);
  head.focus();
  show(START_MS, 1, NOTHING, new Set([key]));
  assert.ok(at.plan.children[2] === block, "opening keeps the block");
  assert.ok(block.children[0] === head, "opening keeps its heading");
  assert.ok(log.focused === head, "opening keeps focus");
  assert.equal(head.getAttribute("aria-expanded"), "true");
  assert.equal(blocksOf(at.plan)[2]?.[0], "▍codex-personal  Plus  ● 1m ▾");
  const details = block.children.at(-1);
  assert.equal(details?.className, "b-details");
  assert.deepEqual(
    details?.children.map((line) => line.children.map(wide)),
    [
      ["codex-personal", "  Plus"],
      ["status", "● live · ✗ weekly limit"],
      ["5h", "no reading"],
      ["week", "100.0% used, 20% of the time passed · resets in 5d15h (2026-11-16 23:30 UTC) · limited: weekly limit"],
      ["read", "1m ago (2026-11-11 08:29 UTC)"],
      ["source", "live Codex app-server account query"],
      ["credits", "1,200"],
      ["live", "off: the demo has no account to ask"],
    ],
  );
  // Another account's block stays closed, and a tick keeps this one open.
  assert.equal(at.plan.children[1]?.children.at(-1)?.className, "b-limit");
  // A line that says the same keeps its element, so a selection in it holds.
  const source = details?.children[5];
  show(START_MS + 60_000, 1, NOTHING, new Set([key]));
  assert.ok(block.children.at(-1) === details, "a tick keeps the details");
  assert.ok(details?.children[5] === source, "a tick keeps the source line");
  assert.ok(log.focused === head, "a tick keeps focus");
  show(START_MS + 60_000);
  assert.equal(head.getAttribute("aria-expanded"), "false");
  assert.ok(block.children.every((line) => line.className !== "b-details"));
  assert.ok(log.focused === head, "closing keeps focus");
});

test("PLAN keeps the keyboard with a home when accounts join and split", () => {
  let stage = "apart";
  const { at, show, log } = page((snapshot) => {
    const [claude, work, personal, last] = snapshot.account_usage;
    if (stage === "joined") work.same_account = personal.same_account = work.home_id;
    if (stage === "personal") snapshot.account_usage = [claude, personal, last];
    if (stage === "gone") snapshot.account_usage = [claude, last];
  });
  const button = (/** @type {number} */ atIndex) => at.plan.children[atIndex]?.children[0];
  show(START_MS);
  const old = button(2);
  assert.ok(old);
  old.focus();
  stage = "joined";
  show(START_MS, 2);
  assert.equal(at.plan.children.length, 3);
  assert.ok(log.focused === button(1), "the joined account has focus");
  assert.equal(log.focused?.getAttribute("aria-expanded"), "false");
  stage = "apart";
  show(START_MS, 3);
  assert.ok(log.focused === button(1), "the first home has focus after a split");
  stage = "joined";
  show(START_MS, 4);
  assert.ok(log.focused === button(1), "the joined account gets focus again");
  stage = "personal";
  show(START_MS, 5);
  assert.ok(log.focused === button(1), "the remaining home has focus");
  stage = "gone";
  show(START_MS, 6);
  assert.ok(log.focused === button(1), "focus moves to the next account");
  at.agents.focus();
  stage = "joined";
  show(START_MS, 7);
  assert.ok(log.focused === at.agents, "regrouping leaves the sessions focused");
});

test("an open block stays open and keeps the focus when an account before it leaves PLAN", () => {
  let gone = false;
  const { at, show, log } = page((snapshot) => {
    if (gone) snapshot.account_usage.shift();
  });
  show(START_MS);
  const block = /** @type {Element} */ (at.plan.children[2]);
  const head = /** @type {Element} */ (block.children[0]);
  const open = new Set([block.dataset["block"] ?? ""]);
  head.focus();
  show(START_MS, 1, NOTHING, open);
  gone = true;
  show(START_MS, 2, NOTHING, open);
  assert.ok(at.plan.children[1] === block, "the open account moves up");
  assert.equal(head.getAttribute("aria-expanded"), "true");
  assert.ok(log.focused === head, "focus moves with the open account");
});

test("a PLAN head shows a long home label whole, and a scoped label is its period and a word, with its whole name as its title", () => {
  // The longest label a home may have: 64 letters, digits, dots, underscores or hyphens.
  const label = "a-home-label-of-the-longest-length-a-configuration-may-give-it.6";
  assert.equal(label.length, 64);
  const scope = "A model family with a long name that no block holds";
  const { at, show } = page((snapshot) => {
    const [claude, codex] = snapshot.account_usage;
    codex.profile = label;
    const fable = claude.windows.find((/** @type {any} */ w) => w.scope !== null);
    codex.windows.push({ ...fable, scope });
  });
  show(START_MS);
  const codex = /** @type {Element} */ (at.plan.children[1]);
  assert.equal(codex.children[0]?.children[0]?.textContent, `▍Codex · ${label}  Business`);
  const scoped = codex.children.map((line) => line.children[1]?.children[0]).find((part) => part?.title === `${scope} week`);
  assert.equal(scoped?.textContent, "week · A");
  const own = at.plan.children[0]?.children[1]?.children[1]?.children[0];
  assert.equal(own?.textContent, "5h");
  assert.ok(!own?.title, "an account-wide label names no scope");
  // A head's bar and a missing window's dashed meter are drawings.
  assert.equal(codex.children[0]?.children[0]?.children[0]?.attributes["aria-hidden"], "true");
  const figures = at.plan.children.flatMap((block) => block.children.flatMap((line) => line.children[2]?.children ?? []));
  const dashed = figures.filter((part) => part.textContent === "╌".repeat(10));
  assert.ok(dashed.length > 0);
  assert.ok(dashed.every((part) => part.attributes["aria-hidden"] === "true"));
});

test("a limit of the account itself has a line of its own, after those of its windows", () => {
  const { at, show } = page((snapshot) => {
    snapshot.account_usage[0].status.limited = "credits";
  });
  show(START_MS);
  const [limits, ...others] = at.plan.children.map((block) => block.children.filter((line) => line.className.startsWith("b-limit")));
  assert.deepEqual(limits?.map((line) => line.className), ["b-limit", "b-limit", "b-limit", "b-limit b-own"]);
  assert.deepEqual(limits?.slice(3).map(heard), ["reached account · credits"]);
  assert.ok(others.flat().every((line) => line.className === "b-limit"));
});

test("PLAN without an account says so, and whether live usage is on", () => {
  const { at, show } = page((snapshot) => (snapshot.account_usage = []));
  show(START_MS);
  assert.equal(at.planPane.hidden, false);
  assert.deepEqual(blocksOf(at.plan), [["No usage readings.", "liveoff: the demo has no account to ask"]]);
});

test("HELP explains the page's keys, and every state and term in the terminal's words and colours", () => {
  const { at, blank, show, setup } = page();
  blank();
  assert.equal(at.helpPane.hidden, false);
  const said = (/** @type {Element | undefined} */ node) => (node?.children ?? []).map((field) => field.children.map((part) => part.textContent));
  const [keys, states, terms] = at.help.children;
  assert.deepEqual(
    at.help.children.map((section) => section.children[0]?.textContent),
    ["KEYS", "STATES", "TERMS"],
  );
  assert.ok(said(keys?.children[1]).some(([key]) => key === "PgUp PgDn"));
  assert.deepEqual(
    said(states?.children[1]),
    setup.legend.states.map(({ mark, word, text }) => [`${mark} ${word}`, text]),
  );
  assert.deepEqual(
    said(terms?.children[1]),
    setup.legend.terms.map(({ term, text }) => [term, text]),
  );
  // Every state that AGENTS can show has its word here, in AGENTS' colour.
  show(START_MS);
  const legend = new Map(setup.legend.states.map(({ word, role }) => [word, role]));
  for (const { label, role } of Object.values(SHOWN)) assert.equal(legend.get(label), role, label);
  assert.ok(at.help.children[1] === states, "refresh keeps the HELP legend");
});

test("EVENTS lists newest first, and each COVERAGE mark says its severity", () => {
  const { at, show } = page();
  show(START_MS);
  assert.equal(at.eventsTitle.textContent, "EVENTS");
  assert.equal(at.events.children[0]?.textContent, "  3m ▲ Antigravity · gemini-4-flash · Review the cache eviction started");
  assert.equal(at.helpersTitle.textContent, "HELPERS · not counted as agents");
  // The browser cuts a long label or detail: its title has it whole.
  assert.deepEqual(at.helpers.children[0]?.children.map((cell) => cell.title), ["Codex app server", "VS Code · no loaded threads", "", ""]);
  assert.equal(at.coverageTitle.textContent, "COVERAGE · 2 gaps");
  assert.deepEqual(
    at.coverage.children.map((note) => note.children[0]?.children.map((part) => part.textContent)),
    [
      ["○ ", "note"],
      ["◐", "warning"],
      ["◐", "warning"],
      ["○", "note"],
      ["○", "note"],
      ["○", "note"],
    ],
  );
});

test("each run of a TIMELINE strip has its cells in any font", () => {
  const { at, show } = page();
  show(START_MS);
  const strips = at.timeline.children.filter((row) => row.className === "t-row").map((row) => row.children[1]?.children[0]);
  assert.equal(strips.length, 17);
  // A group's name also has the strips' room.
  const groups = at.timeline.children.filter((row) => row.className === "t-group");
  assert.deepEqual(groups.map((row) => row.children[0]?.attributes["colspan"]), groups.map(() => "2"));
  for (const strip of strips) {
    assert.deepEqual(strip?.children.map((form) => [form.className, form.textContent.length]), [["long", 100], ["full", 60], ["short", 20]]);
    const runs = strip?.children.flatMap((form) => form.children) ?? [];
    for (const run of runs) assert.equal(run.style["width"], run.textContent.trim() === "" ? undefined : `${run.textContent.length}ch`);
  }
});

test("TIMELINE has WROTE's cell on every line and the legend of what it shows, also when the filter leaves one subagent", () => {
  const { at, show } = page();
  const legend = () => at.timelineLegend.children.map((item) => item.textContent);
  for (const [filter, states] of /** @type {const} */ ([["", ["1+ working 1h", "2+ at once 1h", "peak 5", "▆ working", "◆ waiting", "❯ shell", "✗ failed", "▁ idle", "║ suspended", "… quiet", "? unknown", "blank: no history"]], ["scan fixtures", ["▆ working", "◆ waiting", "▁ idle", "blank: no history"]]])) {
    show(START_MS, 1, NOTHING, new Set(), {}, null, null, filter);
    assert.deepEqual(legend(), states);
    for (const row of at.timeline.children) {
      assert.deepEqual(row.children.slice(-3).map((cell) => cell.className), ["cell t-time a-right", "cell t-time a-right", "cell t-time a-right t-wrote"]);
    }
  }
  assert.equal(at.timeline.children.at(-1)?.textContent, "", "no session of its own to add up");
});

test("EVENTS keeps focus on a session while its age changes", () => {
  const { log, at, show } = page();
  show(START_MS);
  const event = at.events.children[0];
  const link = event?.children[2]?.children[0];
  assert.ok(link && link.tag === "button");
  const age = event?.children[0]?.textContent;
  link.focus();
  show(START_MS + 60_000);
  assert.notEqual(at.events.children[0]?.children[0]?.textContent, age);
  assert.ok(log.focused === link, "the event keeps focus");
});

test("a line of EVENTS leads to its session while the page shows it, and Tab stops at the first that does", () => {
  /** @type {(string | null)[]} */
  const ended = [];
  let [later, newer] = [0, false];
  const { at, show } = page((snapshot) => {
    const [first, second] = snapshot.events;
    ended[0] = first.row_id;
    if (newer) snapshot.events.unshift({ ...second, at_ms: second.at_ms + 200_000, row_id: "claude-notes" });
    // It ended and came back in its row a second later.
    snapshot.events.splice(2, 0, { ...second, at_ms: second.at_ms - 1000, kind: "ended", message: "No longer observed: scan fixtures" });
    snapshot.agents = snapshot.agents.filter((/** @type {any} */ agent) => !ended.includes(agent.row_id));
    // The demo dates its events anew on each pass.
    snapshot.captured_at_ms += later;
    for (const event of snapshot.events) event.at_ms += later;
  });
  const leads = () => at.events.children.map((line) => line.children[2]?.children[0]).map((part) => (part?.tag === "button" ? [part.dataset["row"], part.attributes["tabindex"]] : null));
  const [scout, explorer] = ["claude-ttam-ui-scout", "codex-work-api-explorer"];
  show(START_MS);
  const lines = [...at.events.children];
  assert.deepEqual(lines.slice(0, 3).map((line) => line.textContent), [
    "  3m ▲ Antigravity · gemini-4-flash · Review the cache eviction started",
    "  4m ▲ Claude · haiku-5.5·low · scan fixtures started",
    "  4m ▼ Claude · haiku-5.5·low · scan fixtures ended",
  ]);
  assert.deepEqual(leads().slice(0, 4), [null, [scout, "0"], [scout, "-1"], [explorer, "-1"]]);
  // The one after it is of a session that ended before this.
  assert.equal(leads()[5], null);
  later = 2500;
  show(START_MS + later, 2);
  sameElements(at.events.children, lines);
  // The focus goes by the link's ID, so a newer line above leaves each its own.
  const links = () => at.events.children.map((line) => line.children[2]?.children[0]?.id);
  const before = links();
  newer = true;
  show(START_MS + later, 3);
  assert.deepEqual(links().slice(1), before);
  newer = false;
  ended.push(scout);
  show(START_MS + later, 4);
  assert.deepEqual(leads().slice(0, 4), [null, null, null, [explorer, "0"]]);
});

test("TIMELINE announces changed durations even with the same sum and the same minute peaks", () => {
  let offset = 0;
  const { at, show } = page((snapshot) => {
    for (const agent of snapshot.agents) {
      const first = agent.row_id === "claude-notes";
      agent.timeline = first || agent.row_id === "claude-ttam-ui" ? [
        { activity: "working", since_ms: START_MS - (first ? 60_000 : 40_000 + offset), waiting_for: null },
        { activity: "idle", since_ms: START_MS - (first ? 25_000 : 15_000 + offset), waiting_for: null },
      ] : [];
    }
  });
  const chart = () => at.timeline.children.find((row) => row.className === "t-total")?.children[1]?.children[0];
  show(START_MS);
  assert.match(chart()?.attributes["aria-label"] ?? "", /one session worked for 45s\. Two or more worked at once for 15s\..*peak of 2/);
  offset = 10_000;
  show(START_MS, 2);
  assert.match(chart()?.attributes["aria-label"] ?? "", /one session worked for 35s\. Two or more worked at once for 25s\..*peak of 2/);
});

test("TIMELINE moves the work peak with the hour even when the totals stay the same", () => {
  let ago = 1;
  const { at, show } = page((snapshot) => {
    for (const agent of snapshot.agents) {
      const pair = agent.row_id === "claude-notes" || agent.row_id === "claude-ttam-ui";
      agent.timeline = pair ? [
        { activity: "working", since_ms: START_MS - (ago + 1) * 60_000, waiting_for: null },
        { activity: "idle", since_ms: START_MS - ago * 60_000, waiting_for: null },
      ] : [];
    }
  });
  const chart = () => at.timeline.children.find((row) => row.className === "t-total")?.children[1]?.children[0];
  show(START_MS);
  assert.equal(chart()?.attributes["role"], "img");
  assert.match(chart()?.attributes["aria-label"] ?? "", /peak of 2 occurred most recently between 1 and 2 minutes ago/);
  assert.equal(chart()?.children.length, 60);
  assert.equal(chart()?.children.at(-2)?.title, "1–2 min ago · peak 2 working");
  ago = 0;
  show(START_MS, 2);
  assert.equal(chart()?.children.at(-2)?.className, "r-track");
  assert.equal(chart()?.children.at(-1)?.className, "r-green");
  assert.equal(chart()?.children.at(-1)?.style.height, "100%");
  assert.equal(chart()?.children.at(-1)?.title, "Last minute · peak 2 working");
  assert.match(chart()?.attributes["aria-label"] ?? "", /peak of 2 occurred most recently in the last minute/);
});

test("the minute charts keep a single session above the baseline and only the peak at full height", () => {
  const { at, show } = page((snapshot) => {
    const source = snapshot.agents.find((/** @type {any} */ a) => a.row_id === "claude-sdk-docs");
    snapshot.ended_sessions = [];
    snapshot.agents = Array.from({ length: 32 }, (_, i) => {
      // In each set of four minutes the counts rise from 1 to 16, 31 and 32.
      const minutes = i === 0 ? 4 : i < 16 ? 3 : i < 31 ? 2 : 1;
      const waiting = START_MS - minutes * 60_000;
      return {
        ...source,
        row_id: `row-${i}`,
        conversation: { ...source.conversation, session_id: `session-${i}` },
        activity_since_ms: waiting,
        timeline: [
          { activity: "working", since_ms: START_MS - (minutes + 5) * 60_000, waiting_for: null },
          { activity: "idle", since_ms: START_MS - 5 * 60_000, waiting_for: null },
          { activity: "waiting", since_ms: waiting, waiting_for: "approval" },
        ],
      };
    });
  });
  show(START_MS);
  const work = at.timeline.children.find((row) => row.className === "t-total")?.children[1]?.children[0];
  const wait = at.pausesHead.children.at(-1)?.children[1];
  for (const bars of [work?.children.slice(-9, -5), wait?.children.slice(-4)]) {
    assert.ok(bars);
    const heights = bars.map((bar) => Number.parseFloat(bar.style.height ?? ""));
    // At phone size the strip is 0.9em at 13px. Allow for either edge rounding.
    const pixels = heights.map((height) => 0.9 * 13 * height / 100);
    assert.ok(pixels[0] >= 2 && pixels[0] < pixels[1], pixels.join(" "));
    assert.ok(pixels[2] > pixels[1] && pixels[2] <= pixels[3] - 1, pixels.join(" "));
    assert.equal(heights[1], 50);
    assert.equal(heights[3], 100);
  }
});

test("TIMELINE keeps focus on a session as its strip and totals advance", () => {
  let seconds = 21;
  const { log, at, show } = page((snapshot) => {
    snapshot.agents.length = 1;
    snapshot.agents[0].timeline = [{ activity: "working", since_ms: START_MS - seconds * 1000, waiting_for: null }];
  });
  const session = () => at.timeline.children.find((line) => line.className === "t-row");
  show(START_MS);
  const link = session()?.children[0]?.children[0];
  assert.ok(link && link.tag === "button");
  assert.equal(session()?.children[2]?.textContent, "21s");
  link.focus();
  seconds = 43;
  show(START_MS, 2);
  assert.ok(log.focused === link, "the session keeps focus");
  assert.equal(session()?.children[2]?.textContent, "43s");
  assert.match(heard(session()?.children[1]), /working 43s/);
});

test("Tab stops at the first line of TIMELINE that leads to a session", () => {
  const { at, show } = page();
  show(START_MS);
  const buttons = at.timeline.children.flatMap((row) => row.children[0]?.children ?? []).filter((part) => part.tag === "button");
  assert.deepEqual(buttons.map((button) => button.attributes["tabindex"]), Array.from({ length: 17 }, (_, index) => (index === 0 ? "0" : "-1")));
});

test("PAUSES keeps the focused agent when a wait closes and the order changes", () => {
  let answered = false;
  const { log, at, show } = page((snapshot) => {
    snapshot.ended_sessions = [];
    snapshot.agents.length = 2;
    const [main] = snapshot.agents;
    for (const agent of snapshot.agents) {
      agent.activity = "waiting";
      agent.waiting_for = "question";
      agent.timeline = [{ activity: "waiting", since_ms: START_MS - (agent === main ? 15_000 : 12_000), waiting_for: "question" }];
    }
    if (answered) {
      main.activity = "working";
      main.waiting_for = null;
      main.timeline.push({ activity: "working", since_ms: START_MS - 4_000, waiting_for: null });
    }
  });
  show(START_MS);
  const [, main, child] = at.pauses.children;
  const button = main?.children[3]?.children[0];
  assert.ok(button && child && main);
  assert.equal(button.textContent, "ttam-ui");
  assert.equal(button.attributes["tabindex"], "0");
  assert.equal(main.children[0]?.textContent, "15s");
  button.focus();
  answered = true;
  show(START_MS, 2);
  assert.ok(log.focused === button, "the answered pause keeps focus");
  assert.ok(at.pauses.children[2] === main, "the answered pause moves down");
  assert.equal(button.attributes["tabindex"], "-1");
  assert.equal(child.children[3]?.children[0]?.attributes["tabindex"], "0");
  assert.deepEqual(main.children.slice(0, 5).map((cell) => cell.textContent), ["11s", "◆ answer", "4s ago", "ttam-ui", "working"]);
});

test("PAUSES withdraws a link when the same wait moves to ended sessions", () => {
  let ended = false;
  const { at, show } = page((snapshot) => {
    const [main] = snapshot.agents;
    const { row_id, home_id, provider, name, project, worktree_of } = main;
    const timeline = [{ activity: "waiting", since_ms: START_MS - 50_000, waiting_for: "approval" }];
    snapshot.agents = ended ? [] : [{ ...main, activity: "waiting", waiting_for: "approval", timeline }];
    snapshot.ended_sessions = ended
      ? [{ ...snapshot.ended_sessions[0], row_id, home_id, provider, name, project, worktree_of, timeline, last_seen_ms: START_MS }]
      : [];
  });
  const name = () => at.pauses.children[1]?.children[3];
  show(START_MS);
  assert.equal(name()?.children[0]?.tag, "button");
  ended = true;
  show(START_MS, 2);
  assert.equal(name()?.attributes["aria-label"], "Ended session ttam-ui");
  assert.equal(name()?.children.some((part) => part.tag === "button"), false);
  assert.equal(at.pauses.children[1]?.children[4]?.textContent, "ended");
  ended = false;
  show(START_MS, 3);
  assert.equal(name()?.children[0]?.dataset["row"], "claude-ttam-ui");
  assert.equal(name()?.children[0]?.attributes["tabindex"], "0");
});

test("PAUSES keeps ended sessions readable and gives the first live one the tab stop", () => {
  let closed = false;
  const { at, show } = page((snapshot) => {
    const past = snapshot.ended_sessions[0];
    past.name = "Review notes";
    past.timeline = [{ activity: "waiting", since_ms: START_MS - 60 * 60_000, waiting_for: null }];
    if (closed) snapshot.agents = [];
    else snapshot.agents = snapshot.agents.filter((/** @type {any} */ agent) => agent.activity !== "suspended");
  });
  show(START_MS);
  const [, past, current] = at.pauses.children;
  assert.equal(past?.children[3]?.textContent, "▼ Review notes");
  assert.equal(past?.children[3]?.attributes["aria-label"], "Ended session Review notes");
  assert.equal(past?.children[4]?.textContent, "ended");
  assert.equal(past?.children[6]?.textContent, "—");
  assert.equal(past?.children[3]?.children.some((part) => part.tag === "button"), false);
  assert.equal(current?.children[3]?.children[0]?.attributes["tabindex"], "0");
  closed = true;
  show(START_MS, 2);
  assert.equal(at.pausesPane.hidden, false);
  assert.equal(at.pauses.children.length, 2);
  assert.ok(at.pauses.children[1] === past, "the ended session keeps its row");
});

test("PAUSES names its columns and each pause's agent, and an answer keeps the lines that say the same", () => {
  const { at, show } = page();
  show(START_MS);
  assert.equal(at.pausesPane.hidden, false);
  assert.equal(at.pausesTitle.textContent, "PAUSES · the last hour");
  const chart = at.pausesHead.children.at(-1);
  const summary = at.pausesHead.children.slice(0, -1).map((part) => part.textContent).join("");
  assert.equal(summary, "any session waiting 36m · two or more at once 14m · peak 2 · 4 waits, 1 failed period, 1 stop");
  assert.deepEqual(chart?.children.map((part) => part.textContent), ["−1h", "", "now"]);
  assert.equal(chart?.attributes["role"], "img");
  assert.match(chart?.attributes["aria-label"] ?? "", /peak of 2 occurred most recently in the last minute/);
  const bars = chart?.children[1]?.children ?? [];
  assert.equal(bars.length, 60);
  assert.equal(bars[0]?.className, "r-track");
  assert.equal(bars.at(-1)?.style.height, "100%");
  assert.equal(bars[0]?.title, "59–60 min ago · peak 0 waiting");
  assert.equal(bars.at(-1)?.title, "Last minute · peak 2 waiting");
  const [head, ...rows] = at.pauses.children;
  assert.deepEqual(
    head?.children.map((cell) => [cell.textContent, cell.attributes["scope"]]),
    ["TIME↓", "PAUSE", "END", "AGENT", "AT SCAN", "APP", "HOST PID", "PROJECT"].map((label) => [label, "col"]),
  );
  assert.deepEqual([head?.children[0]?.attributes["aria-sort"], heard(head?.children[0])], ["descending", "TIME"]);
  assert.equal(rows.length, 6);
  assert.deepEqual(
    rows[2]?.children.map((cell) => cell.textContent),
    ["28m", "◆ answer", "open", "dev-72", "answer", "Claude", "6001", "~/Dev"],
  );
  assert.deepEqual([rows[2]?.children[3]?.attributes["scope"], rows[2]?.children[3]?.title], ["row", "dev-72"]);
  // A name is a button that leads to its session. Tab stops at the first one.
  const buttons = rows.map((row) => row.children[3]?.children[0]);
  assert.deepEqual(buttons.map((button) => [button?.tag, button?.attributes["tabindex"]]), rows.map((_, index) => ["button", index === 0 ? "0" : "-1"]));
  const agent = byRowId(at.agents).get(buttons[2]?.dataset["row"]);
  assert.ok(cellIn(agent, "agent")?.textContent.includes("dev-72"));
  // The word is read where a phone shows only the mark.
  assert.deepEqual(rows[2]?.children[1]?.children.map((part) => [part.textContent, part.attributes["aria-hidden"]]), [["◆", "true"], [" answer", undefined]]);
  show(START_MS, 2);
  sameElements(at.pauses.children, [head, ...rows]);
  assert.ok(at.pausesHead.children.at(-1) === chart, "the chart stays in place");
});

test("PROJECTS keeps the focused folder when SHARE moves to a different column", () => {
  const { log, at, show } = page();
  show(START_MS);
  const folder = at.projects.children[1]?.children.at(-1)?.children[0];
  assert.ok(folder && folder.dataset["folder"]);
  folder.focus();
  show(START_MS, 2, NOTHING, new Set(), { projects: "waited" });
  assert.ok(log.focused === folder, "the folder keeps focus");
  const lines = at.projects.children.slice(1);
  assert.deepEqual(lines.map((line) => line.children.at(-1)?.children[0]?.attributes["tabindex"]), lines.map((_, i) => i === 0 ? "0" : "-1"));
  assert.equal(folder.attributes["tabindex"], "-1");
  assert.ok(lines.every((line) => line.children[3]?.className.includes("u-share")));
});

test("PROJECTS moves SHARE with its heading when SHARE and WROTE both read as a dash", () => {
  const { at, show } = page((snapshot) => {
    snapshot.agents = snapshot.agents.filter((/** @type {any} */ agent) => agent.activity === "unknown");
    snapshot.ended_sessions = [];
  });
  const cells = () => at.projects.children[1]?.children.slice(1, 3).map((cell) => [wide(cell), cell.className.includes("u-share")]);
  show(START_MS);
  assert.deepEqual(cells(), [["—", true], ["—", false]]);
  show(START_MS, 2, NOTHING, new Set(), { projects: "wrote" });
  assert.deepEqual(cells(), [["—", false], ["—", true]]);
});

test("PROJECTS sorts by each of its three amounts, and a folder's title says it whole", () => {
  const { at, show } = page();
  show(START_MS);
  assert.deepEqual([at.projectsPane.hidden, at.projectsTitle.textContent], [false, "PROJECTS · the last hour"]);
  assert.equal(at.projectsHead.textContent, "11 projects · worked 3h42 · waited 50m · wrote 41k");
  const heads = () => at.projects.children[0]?.children.map((cell) => `${cell.textContent} ${cell.children[0]?.dataset["order"] ?? ""} ${cell.attributes["aria-sort"] ?? ""}`.trim());
  const rest = ["AGENTS", "SESSIONS", "PROJECT"];
  assert.deepEqual(heads(), ["WORKED↓ worked descending", "WORK SHARE", "WROTE wrote", "WAITED waited", ...rest]);
  const folders = () => at.projects.children.slice(1).map((row) => row.children.at(-1));
  const long = folders()[4];
  assert.deepEqual([long?.textContent, long?.title, long?.attributes["scope"], long?.children[0]?.className], [...Array(2).fill("~/Dev/Bookstore/docs/sdk/reference"), "row", "path leads"]);
  assert.equal(folders().at(-1)?.textContent, "~/notes");
  show(START_MS, 2, NOTHING, new Set(), { projects: "wrote" });
  assert.deepEqual(heads(), ["WORKED worked", "WROTE↓ wrote descending", "WROTE SHARE", "WAITED waited", ...rest]);
  assert.equal(at.projects.children[0]?.children[2]?.children[0]?.textContent, "WROTE ", "what a narrow pane leaves out");
  assert.equal(folders().at(-1)?.textContent, "~/Dev/release");
  show(START_MS, 2, NOTHING, new Set(), { projects: "waited" });
  assert.deepEqual(heads(), ["WORKED worked", "WROTE wrote", "WAITED↓ waited descending", "WAIT SHARE", ...rest]);
});

test("PROJECTS opens the sessions of a folder and returns to the overview when it leaves", () => {
  let gone = false;
  const { at, show } = page((snapshot) => {
    if (!gone) return;
    for (const list of [snapshot.agents, snapshot.ended_sessions]) {
      for (const session of list) {
        session.project = "/other";
        session.worktree_of = null;
      }
    }
  });
  show(START_MS);
  const buttons = at.projects.children.slice(1).map((row) => row.children.at(-1)?.children[0]);
  assert.ok(buttons.every((button, index) => button?.tag === "button" && button.attributes["tabindex"] === (index === 0 ? "0" : "-1")));
  const folder = buttons[0]?.dataset["folder"];
  assert.ok(folder && buttons[0]?.attributes["aria-label"]?.includes("atlas"));
  assert.doesNotMatch(buttons[0]?.id ?? "", /\s/);
  const open = (/** @type {number} */ generation) => show(START_MS, generation, NOTHING, new Set(), {}, folder);
  open(2);
  const [caption, head, live, ended] = at.projects.children;
  assert.equal(caption?.tag, "caption");
  assert.equal(caption?.children[0]?.textContent, "‹ All projects");
  assert.ok(caption?.textContent.endsWith("~/Projects/atlas"));
  assert.equal(at.projectsHead.textContent, "worked 53m · waited 0 · wrote 8.6k");
  assert.equal(head?.children.at(-1)?.textContent, "SESSION");
  assert.equal(live?.children[0]?.textContent, "38m");
  assert.equal(ended?.children[0]?.textContent, "15m");
  assert.equal(ended?.children.at(-1)?.children[0]?.children[0]?.textContent, "ended ");
  assert.equal(live?.children.at(-1)?.title, "Port the tile cache to Rust");
  const link = live?.children.at(-1)?.children[0];
  assert.equal(link?.tag, "button");
  assert.ok(link?.dataset["row"]);
  assert.doesNotMatch(link.id, /\s/);
  assert.equal(link.attributes["tabindex"], "0");
  assert.equal(ended?.children.at(-1)?.children[0]?.tag, "span");
  open(3);
  sameElements(at.projects.children, [caption, head, live, ended]);
  show(START_MS, 3, NOTHING, new Set(), {}, buttons[1]?.dataset["folder"]);
  assert.equal(at.projects.children[0]?.children[1]?.textContent, buttons[1]?.textContent);
  gone = true;
  open(4);
  assert.equal(at.projects.children.length, 2);
  assert.equal(at.projects.children[0]?.children.at(-1)?.textContent, "PROJECT");
  assert.equal(at.projects.children[1]?.children.at(-1)?.textContent, "/other");
});

test("PROJECTS marks a session as ended even when the filter had already removed its link", () => {
  let ended = false;
  const { at, show } = page((snapshot) => {
    const live = snapshot.agents.find((/** @type {any} */ agent) => agent.row_id === "agy-atlas");
    snapshot.agents = ended ? [] : [live];
    snapshot.ended_sessions = ended ? [{ ...snapshot.ended_sessions[0], row_id: live.row_id, name: live.name }] : [];
  });
  show(START_MS);
  const folder = at.projects.children[1]?.children.at(-1)?.children[0]?.dataset["folder"];
  assert.ok(folder);
  const open = (/** @type {number} */ generation) => show(START_MS, generation, NOTHING, new Set(), {}, folder, null, "unrelated");
  const name = () => at.projects.children[2]?.children.at(-1)?.children[0];
  open(2);
  assert.equal(name()?.tag, "span");
  assert.equal(name()?.textContent, "Port the tile cache to Rust");
  ended = true;
  open(3);
  assert.equal(name()?.textContent, "ended Port the tile cache to Rust");
});

test("RESOURCES keeps focus on a host when CPU changes the order", () => {
  let busy = false;
  const { log, at, show } = page((snapshot) => {
    if (busy) {
      for (const host of snapshot.resources) if (host.owner.pid === 7700) host.cpu_percent = 125;
    }
  });
  show(START_MS);
  const host = at.resources.children.find((line) => line.textContent.includes("3 threads"));
  const button = host?.children.at(-1)?.children[0];
  assert.ok(button && button.dataset["host"]);
  assert.equal(button.attributes["tabindex"], "-1");
  button.focus();
  busy = true;
  show(START_MS, 2);
  assert.ok(log.focused === button, "the host keeps focus");
  assert.equal(button.attributes["tabindex"], "0");
  assert.equal(at.resources.children[1]?.children[0]?.textContent, "125%");
  assert.ok(at.resources.children[1]?.children.at(-1)?.children[0] === button, "the button moves with the host");
});

test("RESOURCES opens the agents on one host and leaves PID reuse in the process list", () => {
  let reused = false;
  const { at, show } = page((snapshot) => {
    snapshot.helpers[0].cpu_percent = 125;
    if (reused) {
      for (const { owner } of [...snapshot.resources, ...snapshot.agents]) {
        if (owner.pid === 7700) owner.started = "9999999999999999";
      }
    }
  });
  const button = (/** @type {number} */ atRow) => at.resources.children[atRow]?.children.at(-1)?.children[0];
  show(START_MS);
  assert.equal(button(1)?.tag, "span", "a helper has no agents");
  assert.equal(button(2)?.attributes["tabindex"], "0");
  const shared = at.resources.children.find((line) => line.textContent.includes("3 threads"))?.children.at(-1)?.children[0];
  const host = shared?.dataset["host"];
  assert.ok(host && shared?.attributes["aria-label"]?.includes("host 7700"));
  assert.equal(shared.attributes["tabindex"], "-1");
  const open = (/** @type {number} */ generation) => show(START_MS, generation, NOTHING, new Set(), {}, null, host, "bluetooth");
  open(2);
  const [caption, headings, shell, unknown, idle] = at.resources.children;
  assert.equal(caption?.children[0]?.id, "all-resources");
  assert.match(caption?.textContent ?? "", /HOST 7700 · 1 match · CPU 1\.2% · MEM 340M/);
  assert.deepEqual(headings?.children.map((cell) => cell.textContent), ["STATE", "AGENT"]);
  assert.match(shell?.textContent ?? "", /shell.*Release checklist/);
  assert.match(unknown?.textContent ?? "", /unknown.*Old migration plan/);
  assert.match(idle?.textContent ?? "", /idle.*Debug Bluetooth pairing/);
  assert.equal(button(2)?.tag, "span");
  assert.equal(button(3)?.tag, "span");
  assert.equal(button(4)?.attributes["tabindex"], "0");
  assert.equal(button(4)?.dataset["row"], "codex-work-bluetooth");
  sameElements(at.resources.children, [caption, headings, shell, unknown, idle]);
  reused = true;
  open(3);
  assert.equal(at.resources.children[0]?.tag, "tr");
  assert.equal(at.resources.children.length, 16);
  assert.ok(at.resources.children.every((line) => line.children.at(-1)?.children[0]?.dataset["host"] !== host));
});

test("RESOURCES names its columns, says which one sorts it, and keeps the lines that say the same", () => {
  let ended = false;
  const { at, show } = page((snapshot) => {
    if (ended) snapshot.agents = snapshot.resources = [];
  });
  show(START_MS);
  assert.equal(at.resourcesPane.hidden, false);
  assert.equal(at.resourcesTitle.textContent, "RESOURCES");
  assert.equal(at.resourcesHead.textContent, "all 10 hosts + 5 helpers · CPU 38.6% · MEM 3.1G · agents idle over 1h: 1 host, 380M");
  const heads = () => at.resources.children[0]?.children.map((cell) => [cell.textContent, cell.attributes["scope"], cell.attributes["aria-sort"]]);
  const plain = (/** @type {string[]} */ labels) => labels.map((label) => [label, "col", undefined]);
  const rest = plain(["RECENT CPU", "PEAK CPU", "PID", "AGENTS", "PROVIDER", "PROCESS"]);
  assert.deepEqual(heads(), [["CPU↓", "col", "descending"], ...plain(["CPU SHARE", "MEM"]), ...rest]);
  const buttons = () => at.resources.children[0]?.children.flatMap(({ children: [button] }) => (button?.tag === "button" ? [button.dataset["order"]] : []));
  assert.deepEqual(buttons(), ["cpu", "mem"]);
  const [head, first] = at.resources.children;
  assert.equal(at.resources.children.length, 16);
  assert.deepEqual(first?.children.map((cell) => cell.textContent), ["23.4%", "━━━━━━━━━━  61%", "412M", "▂▂▃▆▅▄▆█▆▅▄▅", "40.0%", "41230", "⠹ working  26m", "Claude", "ttam-ui · T3 Code · ~/Projects/ttam feature/wide-layout"]);
  assert.deepEqual([first?.children[8]?.attributes["scope"], first?.children[8]?.title], ["row", "ttam-ui · T3 Code · ~/Projects/ttam feature/wide-layout  ~/.t3/worktrees/ttam/t3-5e1f0c2d"]);
  // A drawn run has its cells in any font.
  const widths = (/** @type {number} */ index) => first?.children[index]?.children.map((part) => part.style["width"]);
  assert.deepEqual([widths(1), widths(3), widths(6)], [["6ch", "4ch", undefined], Array(12).fill("1ch"), ["1ch", undefined]]);
  show(START_MS, 2);
  sameElements(at.resources.children.slice(0, 2), [head, first]);
  show(START_MS, 3, NOTHING, new Set(), { resources: "mem" });
  assert.deepEqual(heads(), [...plain(["CPU"]), ["MEM↓", "col", "descending"], ...plain(["MEM SHARE"]), ...rest]);
  assert.deepEqual(at.resources.children[2]?.children.slice(0, 3).map((cell) => cell.textContent), ["0.0%", "380M", "━━━━━━━━━━  12%"]);
  ended = true;
  show(START_MS, 4, NOTHING, new Set(), { resources: "mem" });
  assert.deepEqual(heads()?.map(([label]) => label), ["CPU", "MEM↓", "MEM SHARE", "PID", "PROVIDER", "PROCESS"]);
});
