// Writes what view.js says into the page as elements and text, never as
// HTML. A row keeps its element across answers, keyed by its row id; a cell
// or a line that says what it said before keeps its element, and only a
// changed one is put in its place, so a screen reader, the keyboard's focus
// and a text selection are not disturbed by the 1 s tick.
import { providerRole } from "./agents.js";
import { unseen } from "./cells.js";
import { goOn, tabStop } from "./selection.js";
import { COLUMNS as PAUSE_COLUMNS } from "./pauses.js";
import { REACHED } from "./plan.js";
import { STRIPS, axis } from "./timeline.js";

/** @typedef {import("./cells.js").Seg} Seg */
/** @typedef {import("./agents.js").RowView} RowView */
/** @typedef {import("./agents.js").HostParts} HostParts */
/** @typedef {import("./agents.js").Own} Own */
/** @typedef {import("./plan.js").GroupUsage} GroupUsage */
/** @typedef {import("./plan.js").Block} Block */
/** @typedef {import("./view.js").Text} Text */
/** @typedef {import("./selection.js").Selection} Selection */

/**
 * A child element by its key, what it says, and how to build it or update the previous element.
 * @typedef {{ key: string, said: string, make: (previous?: HTMLElement) => HTMLElement }} Child
 * @typedef {Map<string, { node: HTMLElement, said: string }>} Shown
 */

/** Columns whose text the browser may cut, which keep the whole text as a title. */
const CUT = new Set(["surface", "agent", "project", "model", "last"]);
/** The terminal's mark of a value it does not know. */
const UNKNOWN = /^\s*[—?]\s*$/u;
/** The signs of lines, meters and sparklines: box drawing and block elements. */
const LINES = /[\u2500-\u259f]/u;

/**
 * `parent`'s children made `children`: one whose key and text are as shown
 * before keeps its element where it is, and only the others are put in or
 * taken out. The child that holds `focused` is never moved: a browser drops
 * the focus of an element it takes out, also to put it back at once, so the
 * others move around it.
 * @param {HTMLElement} parent
 * @param {Shown} shown
 * @param {readonly Child[]} children
 * @param {Element | null} focused
 * @returns {Shown}
 */
function place(parent, shown, children, focused) {
  /** @type {Shown} */
  const next = new Map();
  for (const child of children) {
    const kept = shown.get(child.key);
    next.set(child.key, { node: kept !== undefined && kept.said === child.said ? kept.node : child.make(kept?.node), said: child.said });
  }
  const after = [...next.values()].map((entry) => entry.node);
  const staying = new Set(after);
  for (const { node } of shown.values()) if (!staying.has(node)) node.remove();
  const pinned = focused === null ? undefined : after.find((node) => node.contains(focused));
  let at = parent.firstChild;
  for (const node of after) {
    if (node === at) at = node.nextSibling;
    else if (node === pinned) {
      // Every child between here and it belongs after it, in the order it is in.
      const between = [];
      for (let child = at; child !== null && child !== pinned; child = child.nextSibling) between.push(child);
      const end = pinned.nextSibling;
      for (const child of between) parent.insertBefore(child, end);
      at = pinned.nextSibling;
    } else parent.insertBefore(node, at);
  }
  return next;
}

/** @param {HTMLElement} node @param {string} name @param {string | null} value */
function setData(node, name, value) {
  if ((node.dataset[name] ?? null) === value) return;
  if (value === null) delete node.dataset[name];
  else node.dataset[name] = value;
}

/** @param {Element} node @param {string} name @param {string | null} value */
function setAttribute(node, name, value) {
  if (node.getAttribute(name) === value) return;
  if (value === null) node.removeAttribute(name);
  else node.setAttribute(name, value);
}

/** @param {HTMLElement} node @param {boolean} hidden */
function setHidden(node, hidden) {
  if (node.hidden !== hidden) node.hidden = hidden;
}

/**
 * Where the page writes each pane.
 * @typedef {object} Places
 * @property {HTMLElement} barLeft
 * @property {HTMLElement} barRight
 * @property {HTMLElement} agents
 * @property {HTMLElement} pane
 * @property {HTMLElement} planPane
 * @property {HTMLElement} plan
 * @property {HTMLElement} detailsPane
 * @property {HTMLElement} detailsTitle
 * @property {HTMLElement} details
 * @property {HTMLElement} endActions
 * @property {HTMLButtonElement} endOpen
 * @property {HTMLButtonElement} endForce
 * @property {HTMLElement} eventsPane
 * @property {HTMLElement} eventsTitle
 * @property {HTMLElement} events
 * @property {HTMLElement} timelinePane
 * @property {HTMLElement} timelineTitle
 * @property {HTMLElement} timeline
 * @property {HTMLElement} timelineLegend
 * @property {HTMLElement} pausesPane
 * @property {HTMLElement} pausesTitle
 * @property {HTMLElement} pausesHead
 * @property {HTMLElement} pauses
 * @property {HTMLElement} projectsPane
 * @property {HTMLElement} projectsTitle
 * @property {HTMLElement} projectsHead
 * @property {HTMLElement} projects
 * @property {HTMLElement} resourcesPane
 * @property {HTMLElement} resourcesTitle
 * @property {HTMLElement} resourcesHead
 * @property {HTMLElement} resources
 * @property {HTMLElement} helpersPane
 * @property {HTMLElement} helpersTitle
 * @property {HTMLElement} helpers
 * @property {HTMLElement} coveragePane
 * @property {HTMLElement} coverageTitle
 * @property {HTMLElement} coverage
 * @property {HTMLElement} helpPane
 * @property {HTMLElement} helpTitle
 * @property {HTMLElement} help
 */

/** @param {string} list @param {string} key */
export const listId = (list, key) => `${list}-${encodeURIComponent(key)}`;

/**
 * @param {Pick<Document, "createElement" | "activeElement">} doc
 * @param {Places} at
 */
export function createDom(doc, at) {
  /** @param {HTMLElement} parent @param {Shown} shown @param {readonly Child[]} children */
  const sync = (parent, shown, children) => place(parent, shown, children, doc.activeElement);
  /** @param {string} tag @param {string} className @param {string} [role] */
  const element = (tag, className, role) => {
    const node = doc.createElement(tag);
    node.className = className;
    if (role !== undefined) node.setAttribute("role", role);
    return node;
  };
  /** Signs that no screen reader says. app.css keeps them to their cells in any font. @param {HTMLElement} node @param {string} text */
  const signs = (node, text) => {
    node.setAttribute("aria-hidden", "true");
    node.className = `${node.className} drawn${LINES.test(text) ? " bar" : ""}`.trim();
    node.style.width = `${text.length}ch`;
    node.textContent = text;
    return node;
  };
  /** Text with a sign in it that a screen reader skips, or says as `spoken`. @param {HTMLElement} node @param {string} text @param {string} sign @param {string | undefined} spoken */
  const speak = (node, text, sign, spoken) => {
    const at = text.indexOf(sign);
    const part = (/** @type {string} */ words, className = "") => {
      const one = element("span", className);
      one.textContent = words;
      return words === "" ? [] : [one];
    };
    node.replaceChildren(
      ...part(text.slice(0, at)),
      signs(doc.createElement("span"), sign),
      ...part(spoken ?? "", "visually-hidden"),
      ...part(text.slice(at + sign.length)),
    );
    return node;
  };
  /** @param {Seg} seg */
  const span = (seg) => {
    const [text, role] = seg;
    const flags = /** @type {readonly import("./cells.js").Flag[]} */ (seg.slice(2));
    const after = (/** @type {string} */ name) => flags.find((flag) => flag.startsWith(name))?.slice(name.length);
    const [spoken, sign] = [after("as:"), after("sign:")];
    const node = doc.createElement("span");
    if (role !== undefined) {
      const provider = role.startsWith("provider-") ? role.slice("provider-".length) : null;
      node.className = [provider === null ? `r-${role}` : "r-provider", ...flags.filter((flag) => !unseen(flag))].join(" ");
      if (provider !== null) node.dataset["provider"] = provider;
    }
    if (spoken !== undefined || sign !== undefined) return speak(node, text, sign ?? text, spoken);
    // The numbers, the words and the rows' order say it.
    if (flags.includes("drawn")) return signs(node, text);
    // A screen reader says what the mark means.
    if (role === "shade" && UNKNOWN.test(text)) return speak(node, text, text, "unknown");
    node.textContent = text;
    return node;
  };
  /** @param {string} tag @param {string} className @param {readonly Seg[]} segs @param {string} [role] */
  const holding = (tag, className, segs, role) => {
    const node = element(tag, className, role);
    node.replaceChildren(...segs.map((seg) => span(seg)));
    return node;
  };
  /** What a row of EVENTS, TIMELINE, PAUSES, PROJECTS or RESOURCES names, as the button that leads to its session. @param {string} id @param {string} row @param {readonly Seg[]} name */
  const leading = (id, row, name) => {
    const button = holding("button", "leads", name);
    button.id = id;
    button.dataset["row"] = row;
    return button;
  };
  /** A folder and its branch in `node`. Of a worktree's own folder and its repository app.css shows the first where the branch has no room. @param {HTMLElement} node @param {readonly Seg[]} segs @param {Own | undefined} own */
  const writeProject = (node, segs, own) => {
    const [path, ...branch] = segs;
    const parts = own?.always || path === undefined ? [] : [holding("span", "path", [path])];
    if (own !== undefined) parts.unshift(holding("span", own.always ? "path" : "path own", [own.path]));
    if (branch.length > 0) parts.push(holding("span", "branch", branch));
    node.replaceChildren(...parts);
  };
  /** What PROJECT's title says, whole. @param {readonly Seg[]} segs @param {Own | undefined} own */
  const projectTitle = (segs, own) => [textOf(segs), ...(own === undefined ? [] : [own.path[0]])].join("  ");
  /** A cell in its column, numbered as the header numbers it. @param {readonly Seg[]} segs @param {string} column @param {string} align @param {number} index */
  const cellAt = (segs, column, align, index) => {
    const cell = holding("div", `cell c-${column} a-${align}`, segs, "gridcell");
    cell.setAttribute("aria-colindex", String(index + 1));
    return cell;
  };
  /** @param {readonly Seg[]} segs */
  const textOf = (segs) => segs.map((seg) => seg[0]).join("");
  /**
   * `full` and its short form, of which app.css shows one by the table's width.
   * @param {HTMLElement} node @param {readonly Seg[]} full @param {readonly Seg[]} short
   */
  const forms = (node, full, short) => {
    node.replaceChildren(holding("span", "full", full), holding("span", "short", short));
    return node;
  };

  /** @type {Shown} */
  let left = new Map();
  /** @type {Shown} */
  let right = new Map();
  /** @type {Map<string, { node: HTMLElement, cells: Shown }>} */
  let rows = new Map();
  /** @type {Shown} */
  let lines = new Map();
  /** @type {Shown} */
  let plan = new Map();
  /** @type {Map<string, { node: HTMLElement, head: HTMLElement, homes: string[], parts: Shown, lines: Shown, details: HTMLElement, facts: Shown }>} */
  let planBlocks = new Map();
  /** @type {Shown} */
  let detailsTitle = new Map();
  /** @type {Shown} */
  let details = new Map();
  /** @type {Shown} */
  let eventsTitle = new Map();
  /** @type {Shown} */
  let events = new Map();
  /** @type {Shown} */
  let timelineTitle = new Map();
  /** @type {Shown} */
  let timeline = new Map();
  /** @type {Shown} */
  let timelineLegend = new Map();
  /** @type {Shown} */
  let pausesTitle = new Map();
  /** @type {Shown} */
  let pausesHead = new Map();
  /** @type {Shown} */
  let pauses = new Map();
  /** @returns {{ title: Shown, head: Shown, rows: Shown }} */
  const nothing = () => ({ title: new Map(), head: new Map(), rows: new Map() });
  const lists = { projects: nothing(), resources: nothing() };
  /** @type {Shown} */
  let helpersTitle = new Map();
  /** @type {Shown} */
  let helpers = new Map();
  /** @type {Shown} */
  let coverageTitle = new Map();
  /** @type {Shown} */
  let coverage = new Map();
  /** @type {Shown} */
  let helpTitle = new Map();
  /** @type {Shown} */
  let help = new Map();

  /** @param {NonNullable<Text["bar"]>["left"]} items @returns {Child[]} */
  const barItems = (items) =>
    items.map((item) => ({
      key: item.key,
      said: JSON.stringify(item.segs),
      make: () => {
        const node = holding("span", "item", item.segs);
        node.dataset["key"] = item.key;
        return node;
      },
    }));

  /** @param {NonNullable<Text["pane"]>["columns"]} columns @returns {Child} */
  const header = (columns) => ({
    key: "head",
    said: JSON.stringify(columns),
    make: () => {
      const node = element("div", "head", "row");
      node.replaceChildren(
        ...columns.map((column, index) => {
          const cell = element("div", `cell c-${column.id} a-${column.align}`, "columnheader");
          cell.setAttribute("aria-colindex", String(index + 1));
          if (column.short === undefined) cell.textContent = column.label;
          else forms(cell, [[column.label]], [[column.short]]);
          return cell;
        }),
      );
      return node;
    },
  });

  /**
   * A group's usage of its account: `✗ week 100% 5d15h  ● 1m  ✗ 5h  also
   * codex-ci`.
   * @param {GroupUsage} usage
   * @returns {{ node: HTMLElement, text: string }} The usage, and its text in full words.
   */
  function usageOf(usage) {
    const { label, cue } = usage;
    // Without the padding that lines the figures up in the terminal's column.
    const bare = (/** @type {Seg} */ [text, ...roles]) => /** @type {Seg} */ ([text.trim(), ...roles]);
    const reset = bare(usage.reset);
    /** @type {Seg[]} */
    const limit = label === null ? [] : [[label.text, "dim"], [" "], bare(usage.share), ...(reset[0] === "" ? [] : [/** @type {Seg} */ ([" "]), reset]), ["  "]];
    /** @type {Seg[]} */
    const note = usage.note.length > 0 ? [["  "], ...usage.note] : [];
    const said = element("span", "said");
    said.replaceChildren(
      ...(label?.reached ? [span(REACHED)] : []),
      ...limit.map((seg) => span(seg)),
      ...usage.state.map((seg) => span(seg)),
      ...note.map((seg) => span(seg)),
      ...(cue === null ? [] : [span([`  ${cue}`, "dim"])]),
    );
    const node = element("span", "usage");
    node.replaceChildren(said);
    const mark = label?.reached ? "✗ " : "";
    return { node, text: `${mark}${textOf([...limit, ...usage.state, ...note])}${cue === null ? "" : `  ${cue}`}` };
  }

  /**
   * A group's or a host's title cell: the group's usage after its title,
   * `host · 3 threads` before CPU, across every column before CPU. What no
   * longer fits beside the title wraps onto a line the cell hides.
   * @param {readonly Seg[]} title @param {HostParts} parts @param {number} across @param {GroupUsage | undefined} usage
   */
  function titleCell(title, parts, across, usage) {
    const cell = element("div", "cell c-title", "gridcell");
    cell.setAttribute("aria-colindex", "1");
    cell.setAttribute("aria-colspan", String(across));
    const children = [holding("span", "title", title)];
    const [host, ...note] = parts.label ?? [];
    // The whole heading, without its drawn mark, for where the browser cuts it.
    const whole = [textOf(title.filter((seg) => !seg.slice(2).includes("drawn")))];
    if (usage !== undefined) {
      const { node, text } = usageOf(usage);
      children.push(node);
      whole.push(text);
    }
    if (host !== undefined) {
      // The host's PID, which app.css shows while the table has no PID column.
      const pid = holding("span", "l-pid", [[" "], ...(parts.pid ?? [])]);
      const label = element("span", "label");
      label.replaceChildren(span(host), pid, ...note.map((seg) => span(seg)));
      children.push(label);
      whole.push(textOf([host, [" "], ...(parts.pid ?? []), ...note]));
    }
    cell.title = whole.filter((text) => text !== "").join("  ");
    cell.replaceChildren(...children);
    return cell;
  }

  /** What a row's cells say, each with how to make it. @param {RowView} row @param {readonly string[]} ids @returns {Child[]} */
  function cellsOf(row, ids) {
    if (row.kind !== "agent") {
      const title = row.kind === "group" ? row.title : [];
      const usage = row.kind === "group" ? row.usage : undefined;
      const before = ids.indexOf("cpu");
      const across = before === -1 ? ids.length : before;
      /** @type {Child[]} */
      const cells = [{ key: "title", said: JSON.stringify([title, usage, row.label, row.pid, across]), make: () => titleCell(title, row, across, usage) }];
      for (const column of /** @type {const} */ (["cpu", "mem", "pid"])) {
        const segs = row[column];
        const index = ids.indexOf(column);
        if (segs !== undefined) cells.push({ key: column, said: JSON.stringify([segs, index]), make: () => cellAt(segs, column, "right", index) });
      }
      return cells;
    }
    return Object.entries(row.cells).map(([column, value]) => {
      const index = ids.indexOf(column);
      return {
        key: column,
        said: JSON.stringify([value, index]),
        make: () => {
          const cell = cellAt(value.segs, column, value.align, index);
          if (value.short !== undefined) forms(cell, value.segs, value.short);
          if (column === "project") {
            writeProject(cell, value.segs, value.own);
          }
          // AGENT's title is the name without its tree connectors.
          if (CUT.has(column)) cell.title = column === "project" ? projectTitle(value.segs, value.own) : textOf(column === "agent" ? value.segs.slice(1) : value.segs).trim();
          return cell;
        },
      };
    });
  }

  /** @param {HTMLElement} node @param {string | null} id @param {Selection} selection @param {string | null} stop */
  function mark(node, id, selection, stop) {
    const chosen = id !== null && id === selection.chosen;
    setData(node, "chosen", chosen ? "" : null);
    setAttribute(node, "aria-selected", id === null ? null : String(chosen));
    setAttribute(node, "tabindex", id === null ? null : id === stop ? "0" : "-1");
  }

  /** @param {NonNullable<Text["pane"]>} shown @param {Selection} selection @param {readonly string[]} order */
  function writePane(shown, selection, order) {
    const ids = shown.columns.map((column) => column.id);
    const stop = tabStop(selection, order);
    /** @type {typeof rows} */
    const next = new Map();
    /** @param {string} key @param {string} kind @param {Child[]} cells */
    const line = (key, kind, cells) => {
      const kept = rows.get(key) ?? { node: element("div", kind, "row"), cells: new Map() };
      kept.cells = sync(kept.node, kept.cells, cells);
      next.set(key, kept);
      return kept.node;
    };
    /** @type {Child[]} */
    const children = [header(shown.columns)];
    for (const row of shown.rows) {
      const node = line(row.key, row.kind, cellsOf(row, ids));
      setData(node, "provider", row.provider);
      if (row.kind === "agent") {
        // A row that only shows where a match belongs is not one to choose.
        const id = row.found ? row.row_id : null;
        setData(node, "rowId", id);
        setData(node, "state", row.shown);
        mark(node, id, selection, stop);
      }
      children.push({ key: row.key, said: "", make: () => node });
    }
    const empty = shown.empty;
    if (empty !== null) {
      const make = () => {
        const cell = element("div", "cell c-all", "gridcell");
        cell.textContent = empty;
        return cell;
      };
      const node = line("empty", "empty", [{ key: "all", said: empty, make }]);
      children.push({ key: "empty", said: "", make: () => node });
    }
    rows = next;
    // A row's element is the one kept above under its key, so sync only puts
    // the rows in order.
    lines = sync(at.agents, lines, children);
  }

  /**
   * A block head's parts: the names and plan, the state, and the mark of
   * whether the block is open.
   * @param {Block} block @param {boolean} open @returns {Child[]}
   */
  function headParts(block, open) {
    const role = providerRole(block.provider);
    const [first, ...others] = block.names;
    /** @type {Seg[]} */
    const names = [["▍", role, "drawn"], [first ?? "", role, "bold"]];
    if (others.length > 0) names.push([` + ${others.join(" + ")}`, role]);
    if (block.plan !== null) names.push([`  ${block.plan}`, "subtle"]);
    return [
      { key: "names", said: JSON.stringify(names), make: () => holding("span", "b-names", names) },
      {
        key: "state",
        said: JSON.stringify([block.asking, block.state, open]),
        make: () => {
          const state = element("span", "b-state");
          const asking = span(block.asking ? ["◌ ", "dim", "drawn"] : ["  "]);
          state.replaceChildren(asking, ...block.state.map((seg) => span(seg)), span([open ? " ▾" : " ▸", "dim", "drawn"]));
          return state;
        },
      },
    ];
  }

  /**
   * Lines of the terminal's `U` panel: a label column, and a line of its own
   * where a line has no label.
   * @param {readonly Block["details"][number][]} lines @returns {Child[]}
   */
  const factsOf = (lines) =>
    lines.map(([label, segs], index) => ({
      key: String(index),
      said: JSON.stringify([label, segs]),
      make: () => {
        if (label === null) return holding("div", "b-line", segs);
        const field = element("div", "b-field");
        field.replaceChildren(holding("span", "b-key", [[label, "dim"]]), holding("span", "b-value", segs));
        return field;
      },
    }));

  /**
   * A block's lines after its head, each with how to make it: a line per
   * limit, the account's own reached limit, its extras and its reason.
   * @param {Block} block @returns {Child[]}
   */
  function blockLines(block) {
    /** @type {Child[]} */
    const lines = [];
    block.lines.forEach((limit, index) => {
      lines.push({
        key: `limit ${index}`,
        said: JSON.stringify(limit),
        make: () => {
          const line = element("div", "b-limit");
          const label = holding("span", "b-label", [[limit.label, "subtle"]]);
          if (limit.title !== null) label.title = limit.title;
          const slot = element("span", "b-slot");
          slot.replaceChildren(label);
          // Its space keeps the two words apart, also where they are read or copied.
          if (limit.out !== null) slot.append(holding("span", "b-out", [[` out in ${limit.out}`, "yellow"]]));
          line.replaceChildren(span(limit.mark), slot, holding("span", "b-figure", limit.figure));
          return line;
        },
      });
    });
    if (block.own !== null) {
      const own = block.own;
      lines.push({
        key: "own",
        said: own,
        make: () => {
          const line = element("div", "b-limit b-own");
          line.replaceChildren(span(REACHED), span([own, "red", "bold"]));
          return line;
        },
      });
    }
    if (block.extras.length > 0) {
      lines.push({
        key: "extras",
        said: JSON.stringify(block.extras),
        make: () => {
          const line = element("div", "b-extras");
          line.replaceChildren(...block.extras.map((item) => holding("span", "b-item", item)));
          return line;
        },
      });
    }
    if (block.reason !== null) {
      const reason = block.reason;
      lines.push({ key: "reason", said: reason, make: () => holding("div", "b-reason", [[reason, "dim"]]) });
    }
    return lines;
  }

  /**
   * PLAN's blocks. A block's head is a button that keeps its element, and so
   * the keyboard's focus, while what it says changes; an open block ends
   * with its account's details and whether live usage is on, which also
   * stands where there is no account.
   * @param {NonNullable<Text["plan"]>} pane @param {ReadonlySet<string>} open
   */
  function writePlan(pane, open) {
    /** @type {typeof planBlocks} */
    const next = new Map();
    /** @type {Block["details"][number]} */
    const live = ["live", [[pane.live, "dim"]]];
    const children = pane.blocks.map((block) => {
      const { key } = block;
      const kept = planBlocks.get(key) ?? { node: element("article", "block"), head: element("button", "b-head"), homes: block.homes, parts: new Map(), lines: new Map(), details: element("div", "b-details"), facts: new Map() };
      const shown = open.has(key);
      setData(kept.node, "block", key);
      const label = `${block.names.join(" + ")}${block.plan === null ? "" : `, ${block.plan}`}: ${block.asking ? "refreshing, " : ""}${block.spoken}`;
      if (kept.head.getAttribute("aria-label") !== label) kept.head.setAttribute("aria-label", label);
      if (kept.head.getAttribute("aria-expanded") !== String(shown)) kept.head.setAttribute("aria-expanded", String(shown));
      kept.parts = sync(kept.head, kept.parts, headParts(block, shown));
      const head = { key: "head", said: "", make: () => kept.head };
      if (shown) kept.facts = sync(kept.details, kept.facts, factsOf([...block.details, live]));
      const details = { key: "details", said: "", make: () => kept.details };
      kept.lines = sync(kept.node, kept.lines, [head, ...blockLines(block), ...(shown ? [details] : [])]);
      next.set(key, kept);
      return { key, said: "", make: () => kept.node };
    });
    if (children.length === 0) {
      const make = () => {
        const node = element("div", "b-details b-none");
        node.replaceChildren(...factsOf([[null, [["No usage readings.", "dim"]]], live]).map((line) => line.make()));
        return node;
      };
      children.push({ key: "none", said: pane.live, make });
    }
    const focus = doc.activeElement;
    plan = sync(at.plan, plan, children);
    if (focus !== doc.activeElement) {
      // A new reading can join two homes into one block or split it in two.
      // Keep the focus with a home, even when the block's key has changed.
      const was = [...planBlocks].find(([, block]) => block.head === focus);
      if (was) {
        const [key, { homes }] = was;
        const same = pane.blocks.find((block) => block.homes.some((id) => homes.includes(id)));
        const target = same?.key ?? goOn(key, [...planBlocks.keys()], [...next.keys()]);
        if (target !== null) next.get(target)?.head.focus({ preventScroll: true });
      }
    }
    planBlocks = next;
  }

  /** @param {string} title @param {string} fieldClass @param {readonly (readonly [readonly Seg[], readonly Seg[]])[]} fields */
  function sectionOf(title, fieldClass, fields) {
    const node = element("section", "d-section");
    const heading = element("h3", "d-title r-subtle bold");
    heading.textContent = title;
    const list = element("dl", "d-fields");
    list.replaceChildren(
      ...fields.map(([name, value]) => {
        const field = element("div", fieldClass);
        field.replaceChildren(holding("dt", "", name), holding("dd", "", value));
        return field;
      }),
    );
    node.replaceChildren(heading, list);
    return node;
  }

  /** @param {Text["help"]} shown */
  function writeHelp(shown) {
    setHidden(at.helpPane, shown === null);
    helpTitle = titled(at.helpTitle, helpTitle, shown?.title ?? []);
    help = sync(
      at.help,
      help,
      (shown?.sections ?? []).map(({ title, entries }) => ({
        key: title,
        said: JSON.stringify(entries),
        make: () => sectionOf(title, "k-field", entries.map(([name, text]) => [name, [[text, "text"]]])),
      })),
    );
  }

  /** @param {Text["details"]} shown */
  function writeDetails(shown) {
    setHidden(at.detailsPane, shown === null);
    const buttons = shown?.buttons;
    setHidden(at.endActions, buttons == null);
    if (buttons) {
      const focused = doc.activeElement === at.endForce;
      if (at.endOpen.textContent !== buttons.label) at.endOpen.textContent = buttons.label;
      setHidden(at.endForce, !buttons.force);
      if (focused && !buttons.force) at.endOpen.focus({ preventScroll: true });
    }
    if (shown === null) {
      detailsTitle = sync(at.detailsTitle, detailsTitle, []);
      details = sync(at.details, details, []);
      return;
    }
    detailsTitle = sync(at.detailsTitle, detailsTitle, shown.title.map((seg, index) => ({ key: String(index), said: JSON.stringify(seg), make: () => span(seg) })));
    details = sync(
      at.details,
      details,
      shown.sections.map((section) => ({
        key: section.title,
        said: JSON.stringify(section),
        make: () => sectionOf(section.title, "d-field", section.fields.map(([label, value, role]) => [[[label, "dim"]], [[value, role]]])),
      })),
    );
  }

  /** @param {readonly Seg[]} title @returns {Child[]} */
  const titleParts = (title) => title.map((seg, index) => ({ key: String(index), said: JSON.stringify(seg), make: () => span(seg) }));
  /** @param {HTMLElement} place @param {Shown} shown @param {readonly Seg[]} title */
  const titled = (place, shown, title) => sync(place, shown, titleParts(title));

  /** @param {string} key @param {unknown} content @param {() => HTMLElement} make @returns {Child} */
  const rowPart = (key, content, make) => ({ key, said: JSON.stringify(content), make });

  /** @type {WeakMap<HTMLElement, Shown>} */
  const cellsIn = new WeakMap();
  /**
   * A changing counter must not take the focused button or a text selection
   * in another cell out of the document. Compare cells only in changed rows.
   * The cell keyed "link" holds the button that leads out of this list.
   * @param {string} key
   * @param {string} tag
   * @param {string} kind
   * @param {unknown} content
   * @param {boolean} first
   * @param {() => Child[]} columns
   * @returns {Child}
   */
  function linkedRow(key, tag, kind, content, first, columns) {
    return {
      key,
      said: JSON.stringify([content, first]),
      make: (row = element(tag, kind)) => {
        const cells = sync(row, cellsIn.get(row) ?? new Map(), columns());
        cellsIn.set(row, cells);
        // Rows can change order without changing their buttons.
        const button = cells.get("link")?.node.children[0];
        if (button) setAttribute(button, "tabindex", first ? "0" : "-1");
        return row;
      },
    };
  }

  /** @param {Text["timeline"]} text */
  function writeTimeline(text) {
    setHidden(at.timelinePane, text === null);
    timelineTitle = titled(at.timelineTitle, timelineTitle, text?.title ?? []);
    /** Each form of a strip or its axis, and in their place what a screen reader says. @param {string} tag @param {{ long: readonly Seg[], full: readonly Seg[], short: readonly Seg[] }} segs @param {string} spoken */
    const strip = (tag, segs, spoken) => {
      const drawn = element("span", "strip");
      drawn.setAttribute("aria-hidden", "true");
      drawn.replaceChildren(holding("span", "long", segs.long), holding("span", "full", segs.full), holding("span", "short", segs.short));
      const word = element("span", "visually-hidden");
      word.textContent = spoken;
      const node = element(tag, "cell t-strip");
      node.replaceChildren(drawn, word);
      return node;
    };
    /** @param {string} tag @param {readonly HTMLElement[]} cells */
    const row = (tag, cells) => {
      const node = element("tr", tag);
      node.replaceChildren(...cells);
      return node;
    };
    /** @param {string} tag @param {readonly Seg[]} value @param {number} index */
    const amount = (tag, value, index) => holding(tag, `cell t-time a-right${index === 2 ? " t-wrote" : ""}`, value);
    /** WORKED, WAITED and WROTE, each with nothing in it where a line has none. @param {string} tag @param {readonly (readonly Seg[])[]} [totals] */
    const totalsOf = (tag, totals = [[], [], []]) => totals.map((value, index) => amount(tag, value, index));
    /** @type {Child[]} */
    const children = [];
    if (text !== null && text.lines.length > 0) {
      children.push({
        key: "head",
        said: "",
        make: () => {
          const name = holding("th", "cell t-name", [["AGENT", "dim"]]);
          const heads = totalsOf("th", [[["WORKED", "dim"]], [["WAITED", "dim"]], [["WROTE", "dim"]]]);
          /** @param {number} cells @returns {Seg[]} */
          const axisOf = (cells) => [[axis(cells), "dim"]];
          const ticks = strip("th", { long: axisOf(STRIPS.long), full: axisOf(STRIPS.full), short: axisOf(STRIPS.short) }, "THE LAST HOUR");
          const cells = [name, ticks, ...heads];
          for (const cell of cells) cell.setAttribute("scope", "col");
          return row("t-head", cells);
        },
      });
      const first = text.lines.find((line) => line.row_id !== null);
      for (const line of text.lines) {
        const { key, row_id, strip: hour, worked, waited, wrote } = line;
        children.push(linkedRow(key, "tr", hour === null ? "t-group" : "t-row", line, line === first, () => {
          const name = rowPart(row_id === null ? "name" : "link", [line.name, row_id], () => {
            const node = holding("th", "cell t-name", line.name);
            if (row_id !== null) node.replaceChildren(leading(`timeline ${key}`, row_id, line.name));
            node.setAttribute("scope", hour === null ? "rowgroup" : "row");
            node.title = textOf(line.name.slice(1));
            // Not over the totals, which a narrow pane leaves out.
            if (hour === null) node.setAttribute("colspan", "2");
            return node;
          });
          const cells = [name];
          if (hour !== null) cells.push(rowPart("strip", hour, () => strip("td", hour, hour.spoken)));
          for (const [index, value] of [worked, waited, wrote].entries()) {
            cells.push(rowPart(String(index), value, () => amount("td", [value], index)));
          }
          return cells;
        }));
      }
      const [sessions = [], ...totals] = text.total;
      children.push({
        key: "total",
        said: JSON.stringify([text.total, text.work]),
        make: () => {
          const name = holding("th", "cell t-name", sessions);
          name.setAttribute("scope", "row");
          name.title = textOf(sessions);
          const strip = element("td", "cell t-strip");
          if (text.work) {
            const { any, together, minutes } = text.work;
            const elapsed = `At least one session worked for ${any}. Two or more worked at once for ${together}. `;
            strip.replaceChildren(minuteChart(minutes, "working", elapsed.replaceAll("<1s", "less than one second")));
          }
          return row("t-total", [name, strip, ...totalsOf("td", totals.length === 0 ? undefined : totals)]);
        },
      });
    }
    timeline = sync(at.timeline, timeline, children);
    timelineLegend = sync(
      at.timelineLegend,
      timelineLegend,
      (text?.legend ?? []).map((segs, index) => ({ key: String(index), said: JSON.stringify(segs), make: () => holding("span", "item", segs) })),
    );
  }

  /** @param {readonly number[]} minutes @param {"working" | "waiting"} state @param {string} [elapsed] */
  function minuteChart(minutes, state, elapsed = "") {
    const working = state === "working";
    const peak = Math.max(...minutes);
    const ago = minutes.length - 1 - minutes.lastIndexOf(peak);
    const last = ago === 0 ? "in the last minute" : `between ${ago} and ${ago + 1} minutes ago`;
    const bars = element("span", working ? "work-minutes" : "wait-minutes");
    const chart = working ? bars : element("span", "wait-chart");
    chart.setAttribute("role", "img");
    chart.setAttribute("aria-label", `${elapsed}Most sessions ${state} at once in each minute of the hour. The peak of ${peak} occurred most recently ${last}.`);
    const color = working ? "r-green" : "r-yellow";
    bars.replaceChildren(...minutes.map((count, i) => {
      const bar = element("span", count ? color : "r-track");
      // Even at 0.9em on a phone (11.7px), leave a pixel above the 1px
      // baseline and below the peak when the browser rounds the edges.
      if (count) {
        const height = count === peak ? 100 : Math.min(90, Math.max(18, 100 * count / peak));
        bar.style.height = `${height}%`;
      }
      const before = minutes.length - 1 - i;
      const when = before === 0 ? "Last minute" : `${before}–${before + 1} min ago`;
      bar.title = `${when} · peak ${count} ${state}`;
      return bar;
    }));
    if (!working) chart.replaceChildren(span(["−1h", "dim"]), bars, span(["now", "dim"]));
    return chart;
  }

  /** @param {Text["pauses"]} text */
  function writePauses(text) {
    setHidden(at.pausesPane, text === null);
    pausesTitle = titled(at.pausesTitle, pausesTitle, text?.title ?? []);
    const parts = titleParts(text?.head ?? []);
    if (text?.rows.length && text.minutes) {
      const { minutes } = text;
      parts.push({ key: "minutes", said: JSON.stringify(minutes), make: () => minuteChart(minutes, "waiting") });
    }
    pausesHead = sync(at.pausesHead, pausesHead, parts);
    /** @param {(column: typeof PAUSE_COLUMNS[number], index: number) => HTMLElement} cell */
    const row = (cell) => {
      const node = element("tr", "pause");
      node.replaceChildren(...PAUSE_COLUMNS.map(cell));
      return node;
    };
    const first = text?.rows.findIndex(({ row_id }) => row_id !== null);
    /** @type {Child[]} */
    const children = (text?.rows ?? []).map(({ key, row_id, cells, own }, at) =>
      linkedRow(key, "tr", "pause", [cells, own, row_id], at === first, () =>
        PAUSE_COLUMNS.map(({ id, align }, index) => {
          const segs = cells[index] ?? [];
          const link = id === "agent" && row_id !== null;
          const content = id === "project" ? [segs, own] : link ? [segs, row_id] : segs;
          return rowPart(link ? "link" : id, content, () => {
            const node = holding(id === "agent" ? "th" : "td", `cell p-${id} a-${align}`, segs);
            if (id === "agent") {
              node.setAttribute("scope", "row");
              if (link) node.replaceChildren(leading(`pause ${key}`, row_id, segs));
              else node.setAttribute("aria-label", textOf(segs).replace(/^▼ /, "Ended session "));
            }
            if (id === "project") {
              const project = element("div", own?.always === false ? "c-project" : "c-project whole");
              writeProject(project, segs, own);
              node.replaceChildren(project);
            }
            // The browser cuts a long name or path: the title keeps it whole.
            if (id === "agent" || id === "project") node.title = id === "project" ? projectTitle(segs, own) : textOf(segs);
            return node;
          });
        }),
      ),
    );
    if (children.length > 0) {
      const make = () =>
        row(({ id, label, align }) => {
          const sorted = label.endsWith("↓");
          const node = holding("th", `cell p-${id} a-${align}`, sorted ? [[label.slice(0, -1), "accent", "bold"], ["↓", "accent", "bold", "drawn"]] : [[label, "subtle", "bold"]]);
          node.setAttribute("scope", "col");
          if (sorted) node.setAttribute("aria-sort", "descending");
          return node;
        });
      children.unshift({ key: "head", said: "", make });
    }
    pauses = sync(at.pauses, pauses, children);
  }

  /** A list that its headings sort. @param {keyof typeof lists} name @param {import("./resources.js").List | null} text @param {{ key: string, name: Seg } | null} [showing] */
  function writeList(name, text, showing = null) {
    const shown = lists[name];
    setHidden(at[/** @type {const} */ (`${name}Pane`)], text === null);
    shown.title = titled(at[/** @type {const} */ (`${name}Title`)], shown.title, text?.title ?? []);
    shown.head = titled(at[/** @type {const} */ (`${name}Head`)], shown.head, text?.head ?? []);
    const columns = text?.columns ?? [];
    /** @param {readonly HTMLElement[]} cells */
    const row = (cells) => {
      const node = element("tr", "");
      node.replaceChildren(...cells);
      return node;
    };
    // A helper or a filtered agent has no button. Tab stops at the first one that does.
    const first = name === "projects" && !showing ? 0 : text?.rows.findIndex(({ row_id, host }) => row_id != null || host != null);
    const layout = columns.map(({ id }) => id);
    const children = (text?.rows ?? []).map(({ key, row_id, cells, whole, prefix, host }, atRow) =>
      linkedRow(key, "tr", "", [layout, cells, whole, prefix, row_id, host], atRow === first, () =>
        columns.map(({ id, align }, index) => {
          const segs = cells[index] ?? [];
          const style = `cell u-${id} a-${align}`;
          if (id !== "name" && id !== "folder") return rowPart(id, segs, () => holding("td", style, segs));
          const link = id === "folder" || host != null || row_id != null;
          return rowPart(link ? "link" : id, [id, segs, whole, prefix, row_id, host], () => {
            const node = element("th", style);
            node.setAttribute("scope", "row");
            if (id === "folder" || host != null) {
              const pick = holding("button", host == null ? "path leads" : "u-lines leads", segs);
              pick.id = listId(name, key);
              pick.dataset[host == null ? "folder" : "host"] = key;
              pick.setAttribute("aria-label", host == null ? `Show sessions in ${textOf(whole)}` : `Show agents on host ${host}, ${textOf(whole)}`);
              node.replaceChildren(pick);
            } else if (row_id != null) {
              const pick = leading(listId(name, key), row_id, segs);
              pick.className += " u-lines";
              node.replaceChildren(pick);
            } else {
              const lines = holding("span", "u-lines", segs);
              if (prefix) lines.replaceChildren(holding("span", "u-prefix", [prefix]), ...lines.children);
              node.replaceChildren(lines);
            }
            // The browser cuts a long name or path: the title keeps it whole.
            node.title = textOf(whole);
            return node;
          });
        }),
      ),
    );
    if (text !== null && children.length > 0) {
      const { order } = text;
      const make = () =>
        row(
          columns.map(({ id, label, align, sorts }) => {
            const node = element("th", `cell u-${id} a-${align}`);
            node.setAttribute("scope", "col");
            if (sorts) {
              const sorted = id === order;
              if (sorted) node.setAttribute("aria-sort", "descending");
              const button = holding("button", "", sorted ? [[label, "accent", "bold"], ["↓", "accent", "bold", "drawn"]] : [[label, "subtle", "bold"]]);
              button.id = `${name} ${id}`;
              button.dataset["order"] = id;
              node.replaceChildren(button);
            } else if (id === "share") {
              // A narrow pane says only SHARE, which stands beside its column.
              const of = label.indexOf(" ") + 1;
              node.replaceChildren(holding("span", "u-of", [[label.slice(0, of), "subtle", "bold"]]), span([label.slice(of), "subtle", "bold"]));
            } else node.replaceChildren(span([label, "subtle", "bold"]));
            return node;
          }),
        );
      children.unshift({ key: "head", said: JSON.stringify([order, columns]), make });
      if (showing) {
        const back = () => {
          const caption = element("caption", "list-trail");
          const all = holding("button", "", [[name === "projects" ? "‹ All projects" : "‹ All processes", "accent", "bold"]]);
          all.id = `all-${name}`;
          caption.replaceChildren(all, holding("span", "path", [showing.name]));
          return caption;
        };
        children.unshift({ key: "trail", said: JSON.stringify(showing), make: back });
      }
    }
    shown.rows = sync(at[name], shown.rows, children);
  }

  /** @param {Text} text */
  function writeCards(text) {
    setHidden(at.eventsPane, text.events === null);
    setHidden(at.helpersPane, text.helpers === null);
    setHidden(at.coveragePane, text.coverage === null);
    eventsTitle = titled(at.eventsTitle, eventsTitle, text.events?.title ?? []);
    const shownEvents = text.events;
    const firstLed = shownEvents?.lines.find(({ row_id }) => row_id !== null);
    /** @type {Child[]} */
    const eventItems =
      shownEvents === null
        ? []
        : shownEvents.empty !== null
          ? [{ key: "empty", said: JSON.stringify(shownEvents.empty), make: () => holding("li", "event empty", [/** @type {Seg} */ (shownEvents.empty)]) }]
          : shownEvents.lines.map((line) =>
              linkedRow(line.key, "li", "event", line, line === firstLed, () => {
                const [when, mark, ...what] = line.segs;
                const parts = [];
                if (when !== undefined) parts.push(rowPart("when", when, () => holding("span", "e-age", [when])));
                if (mark !== undefined) parts.push(rowPart("mark", mark, () => holding("span", "e-mark", [mark])));
                parts.push(rowPart(line.row_id === null ? "what" : "link", [what, line.row_id], () => {
                  const node = holding("span", "e-what", what);
                  if (line.row_id !== null) node.replaceChildren(leading(`event ${line.key}`, line.row_id, what));
                  return node;
                }));
                return parts;
              }),
            );
    events = sync(at.events, events, eventItems);
    helpersTitle = titled(at.helpersTitle, helpersTitle, text.helpers?.title ?? []);
    helpers = sync(
      at.helpers,
      helpers,
      (text.helpers?.lines ?? []).map((segs, index) => ({
        key: String(index),
        said: JSON.stringify(segs),
        make: () => {
          const [mark, label, detail, mem, pid] = segs;
          const node = element("tr", "helper");
          /** @param {string} className @param {(Seg | undefined)[]} parts */
          const cell = (className, parts) => {
            const kept = /** @type {Seg[]} */ (parts.filter((part) => part !== undefined));
            const node = holding("td", `cell ${className}`, kept);
            return node;
          };
          const named = cell("h-label", [mark, label]);
          // The browser cuts a long label or detail: the title keeps it whole.
          named.title = textOf(label === undefined ? [] : [label]);
          const told = cell("h-detail", [detail]);
          told.title = textOf(detail === undefined ? [] : [detail]);
          node.replaceChildren(named, told, cell("h-mem a-right", [mem]), cell("h-pid a-right", [pid]));
          return node;
        },
      })),
    );
    coverageTitle = titled(at.coverageTitle, coverageTitle, text.coverage?.title ?? []);
    coverage = sync(
      at.coverage,
      coverage,
      (text.coverage?.lines ?? []).map((line, index) => ({ key: String(index), said: JSON.stringify(line), make: () => holding("li", "note", line) })),
    );
  }

  return {
    /**
     * @param {Text} text
     * @param {Selection} selection
     * @param {ReadonlySet<string>} [open] The keys of the PLAN blocks open to their account's details.
     */
    render(text, selection, open = new Set()) {
      left = sync(at.barLeft, left, barItems(text.bar?.left ?? []));
      right = sync(at.barRight, right, barItems(text.bar?.right ?? []));
      setHidden(at.pane, text.pane === null);
      setData(at.pane, "stale", text.stale ? "" : null);
      if (text.pane !== null) writePane(text.pane, selection, text.ids);
      setHidden(at.planPane, text.plan === null);
      if (text.plan !== null) writePlan(text.plan, open);
      writeDetails(text.details);
      writeCards(text);
      writeTimeline(text.timeline);
      writePauses(text.pauses);
      writeList("projects", text.projects, text.projects?.showing);
      writeList("resources", text.resources, text.resources?.showing);
      writeHelp(text.help);
    },
    /**
     * While the rows are the same, only the old and new picks and Tab stops can change.
     * @param {Selection} before @param {Selection} selection @param {readonly string[]} order
     * @param {Text["details"]} details
     */
    select(before, selection, order, details) {
      const stop = tabStop(selection, order);
      for (const id of new Set([tabStop(before, order), stop, before.chosen, selection.chosen])) {
        if (id === null) continue;
        const node = this.row(id);
        if (node !== null) mark(node, id, selection, stop);
      }
      writeDetails(details);
    },
    /** The element of an agent row, to give it the keyboard's focus. @param {string} id */
    row(id) {
      return rows.get(`agent ${id}`)?.node ?? null;
    },
  };
}
