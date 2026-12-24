// The elements that the page's panes are made of. A row or a cell that says
// what it said before keeps its element, and only a changed one is put in its
// place, so a screen reader, the keyboard's focus and a text selection are not
// disturbed by the 1 s tick.
import { unseen } from "./cells.js";

/** @typedef {import("./cells.js").Seg} Seg */
/** @typedef {import("./agents.js").Own} Own */

/**
 * A child element by its key, what it says, and how to build it or update the previous element.
 * @typedef {{ key: string, said: string, make: (previous?: HTMLElement) => HTMLElement }} Child
 * @typedef {Map<string, { node: HTMLElement, said: string }>} Shown
 */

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
export function setData(node, name, value) {
  if ((node.dataset[name] ?? null) === value) return;
  if (value === null) delete node.dataset[name];
  else node.dataset[name] = value;
}

/** @param {Element} node @param {string} name @param {string | null} value */
export function setAttribute(node, name, value) {
  if (node.getAttribute(name) === value) return;
  if (value === null) node.removeAttribute(name);
  else node.setAttribute(name, value);
}

/** @param {HTMLElement} node @param {boolean} hidden */
export function setHidden(node, hidden) {
  if (node.hidden !== hidden) node.hidden = hidden;
}

/**

/** @param {readonly Seg[]} segs */
export const textOf = (segs) => segs.map((seg) => seg[0]).join("");
/** What PROJECT's title says, whole. @param {readonly Seg[]} segs @param {Own | undefined} own */
export const projectTitle = (segs, own) => [textOf(segs), ...(own === undefined ? [] : [own.path[0]])].join("  ");
/** A part that is made again only when `content` changed. @param {string} key @param {unknown} content @param {() => HTMLElement} make @returns {Child} */
export const part = (key, content, make) => ({ key, said: JSON.stringify(content), make });
/** A part that stays, whose own children are written apart. @param {string} key @param {HTMLElement} node @returns {Child} */
export const fixed = (key, node) => ({ key, said: "", make: () => node });

/** @typedef {ReturnType<typeof elementsOf>} Elements */

/** What makes the elements of `doc`. @param {Pick<Document, "createElement" | "activeElement">} doc */
export function elementsOf(doc) {
  /** The element that has the keyboard's focus. */
  const focused = () => doc.activeElement;
  /**
   * What writes `parent`'s children, and remembers them for the next write.
   * @param {HTMLElement} parent @returns {(children: readonly Child[]) => Shown}
   */
  const keeping = (parent) => {
    /** @type {Shown} */
    let shown = new Map();
    return (children) => (shown = place(parent, shown, children, focused()));
  };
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
    const plain = (/** @type {string} */ words, className = "") => {
      const one = element("span", className);
      one.textContent = words;
      return words === "" ? [] : [one];
    };
    node.replaceChildren(
      ...plain(text.slice(0, at)),
      signs(doc.createElement("span"), sign),
      ...plain(spoken ?? "", "visually-hidden"),
      ...plain(text.slice(at + sign.length)),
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
  /** @param {string} tag @param {string} className @param {readonly HTMLElement[]} children @param {string} [role] */
  const around = (tag, className, children, role) => {
    const node = element(tag, className, role);
    node.replaceChildren(...children);
    return node;
  };
  /** @param {string} tag @param {string} className @param {readonly Seg[]} segs @param {string} [role] */
  const holding = (tag, className, segs, role) => around(tag, className, segs.map(span), role);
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
  /** A column's heading, with an arrow where the rows are sorted by it. @param {string} label @returns {Seg[]} */
  const headingOf = (label, sorted = false) => (sorted ? [[label, "accent", "bold"], ["↓", "accent", "bold", "drawn"]] : [[label, "subtle", "bold"]]);
  /** @param {readonly Seg[]} title */
  const titleParts = (title) => title.map((seg, index) => part(String(index), seg, () => span(seg)));
  /** What writes a pane's title, or the line under it. @param {HTMLElement} parent */
  const titleIn = (parent) => {
    const fill = keeping(parent);
    return (/** @type {readonly Seg[]} */ title = []) => fill(titleParts(title));
  };

  /** @type {WeakMap<HTMLElement, ReturnType<typeof keeping>>} */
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
        const fill = cellsIn.get(row) ?? keeping(row);
        cellsIn.set(row, fill);
        // Rows can change order without changing their buttons.
        const button = fill(columns()).get("link")?.node.children[0];
        if (button) setAttribute(button, "tabindex", first ? "0" : "-1");
        return row;
      },
    };
  }

  return { focused, keeping, element, span, around, holding, headingOf, leading, writeProject, titleParts, titleIn, linkedRow };
}
