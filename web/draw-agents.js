// Writes AGENTS: its header, the lines of groups and hosts, and a row per session.
import { fixed, part, projectTitle, setAttribute, setData, setHidden, textOf } from "./elements.js";
import { REACHED } from "./plan.js";
import { tabStop } from "./selection.js";

/** @typedef {import("./cells.js").Seg} Seg */
/** @typedef {import("./agents.js").RowView} RowView */
/** @typedef {import("./agents.js").HostParts} HostParts */
/** @typedef {import("./plan.js").GroupUsage} GroupUsage */
/** @typedef {import("./elements.js").Child} Child */
/** @typedef {import("./elements.js").Elements} Elements */
/** @typedef {import("./selection.js").Selection} Selection */
/** @typedef {import("./view.js").Text} Text */

/** Columns whose text the browser may cut, which keep the whole text as a title. */
const CUT = new Set(["surface", "agent", "project", "model", "last"]);

/** @param {Elements} make @param {Pick<import("./dom.js").Places, "pane" | "agents">} at */
export function drawAgents({ keeping, element, span, holding, writeProject }, at) {
  const fill = keeping(at.agents);
  /** @type {Map<string, { node: HTMLElement, cells: ReturnType<typeof keeping> }>} */
  let rows = new Map();

  /** A cell in its column, numbered as the header numbers it. @param {readonly Seg[]} segs @param {string} column @param {string} align @param {number} index */
  const cellAt = (segs, column, align, index) => {
    const cell = holding("div", `cell c-${column} a-${align}`, segs, "gridcell");
    cell.setAttribute("aria-colindex", String(index + 1));
    return cell;
  };
  /**
   * `full` and its short form, of which app.css shows one by the table's width.
   * @param {HTMLElement} node @param {readonly Seg[]} full @param {readonly Seg[]} short
   */
  const forms = (node, full, short) => {
    node.replaceChildren(holding("span", "full", full), holding("span", "short", short));
    return node;
  };

  /** @param {NonNullable<Text["pane"]>["columns"]} columns */
  const header = (columns) =>
    part("head", columns, () => {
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
      const cells = [part("title", [title, usage, row.label, row.pid, across], () => titleCell(title, row, across, usage))];
      for (const column of /** @type {const} */ (["cpu", "mem", "pid"])) {
        const segs = row[column];
        const index = ids.indexOf(column);
        if (segs !== undefined) cells.push(part(column, [segs, index], () => cellAt(segs, column, "right", index)));
      }
      return cells;
    }
    return Object.entries(row.cells).map(([column, value]) => {
      const index = ids.indexOf(column);
      return part(column, [value, index], () => {
        const cell = cellAt(value.segs, column, value.align, index);
        if (value.short !== undefined) forms(cell, value.segs, value.short);
        if (column === "project") writeProject(cell, value.segs, value.own);
        // AGENT's title is the name without its tree connectors.
        if (CUT.has(column)) cell.title = column === "project" ? projectTitle(value.segs, value.own) : textOf(column === "agent" ? value.segs.slice(1) : value.segs).trim();
        return cell;
      });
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
      let row = rows.get(key);
      if (row === undefined) {
        const node = element("div", kind, "row");
        row = { node, cells: keeping(node) };
      }
      row.cells(cells);
      next.set(key, row);
      return row.node;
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
      children.push(fixed(row.key, node));
    }
    const empty = shown.empty;
    if (empty !== null) {
      const make = () => {
        const cell = element("div", "cell c-all", "gridcell");
        cell.textContent = empty;
        return cell;
      };
      const node = line("empty", "empty", [part("all", empty, make)]);
      setAttribute(node, "tabindex", "-1");
      children.push(fixed("empty", node));
    }
    rows = next;
    // A row's element is the one kept above under its key, so this only puts
    // the rows in order.
    fill(children);
  }

  /** An agent row, or the message in an empty table. @param {string | null} id */
  const row = (id) => rows.get(id === null ? "empty" : `agent ${id}`)?.node ?? null;

  return {
    /** @param {Text} text @param {Selection} selection */
    show(text, selection) {
      setHidden(at.pane, text.pane === null);
      setData(at.pane, "stale", text.stale ? "" : null);
      if (text.pane !== null) writePane(text.pane, selection, text.ids);
    },
    /** While the rows are the same, only the old and new picks and Tab stops can change. @param {Selection} before @param {Selection} selection @param {readonly string[]} order */
    select(before, selection, order) {
      const stop = tabStop(selection, order);
      for (const id of new Set([tabStop(before, order), stop, before.chosen, selection.chosen])) {
        if (id === null) continue;
        const node = row(id);
        if (node !== null) mark(node, id, selection, stop);
      }
    },
    row,
  };
}
