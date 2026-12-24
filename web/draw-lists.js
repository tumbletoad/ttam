// Writes PROJECTS and RESOURCES, the lists that their headings sort.
import { part, setHidden, textOf } from "./elements.js";

/** @typedef {import("./cells.js").Seg} Seg */
/** @typedef {import("./elements.js").Elements} Elements */
/** @typedef {import("./resources.js").List} List */
/** @typedef {{ key: string, name: Seg }} Showing The folder or the host whose sessions a list shows. */

/** @param {string} list @param {string} key */
export const listId = (list, key) => `${list}-${encodeURIComponent(key)}`;

/** @param {Elements} make @param {"projects" | "resources"} name @param {{ pane: HTMLElement, title: HTMLElement, head: HTMLElement, rows: HTMLElement }} at */
export function drawList({ keeping, titleIn, element, span, around, holding, headingOf, leading, linkedRow }, name, at) {
  const title = titleIn(at.title);
  const head = titleIn(at.head);
  const rows = keeping(at.rows);

  /** @param {Showing} showing */
  const trail = ({ name: shown }) => {
    const all = holding("button", "", [[name === "projects" ? "‹ All projects" : "‹ All processes", "accent", "bold"]]);
    all.id = `all-${name}`;
    return around("caption", "list-trail", [all, holding("span", "path", [shown])]);
  };

  /** @param {List} list */
  const headings = ({ columns, order }) =>
    around("tr", "", columns.map(({ id, label, align, sorts }) => {
      const node = element("th", `cell u-${id} a-${align}`);
      node.setAttribute("scope", "col");
      if (sorts) {
        const sorted = id === order;
        if (sorted) node.setAttribute("aria-sort", "descending");
        const button = holding("button", "", headingOf(label, sorted));
        button.id = `${name} ${id}`;
        button.dataset["order"] = id;
        node.replaceChildren(button);
      } else if (id === "share") {
        // A narrow pane says only SHARE, which stands beside its column.
        const of = label.indexOf(" ") + 1;
        node.replaceChildren(holding("span", "u-of", headingOf(label.slice(0, of))), ...headingOf(label.slice(of)).map(span));
      } else node.replaceChildren(...headingOf(label).map(span));
      return node;
    }));

  /** What leads out of a row: to its folder's or host's sessions, or to its own. @param {List["rows"][number]} row @param {boolean} folder @param {readonly Seg[]} segs */
  const nameOf = ({ key, row_id, whole, prefix, host }, folder, segs) => {
    if (folder || host != null) {
      const pick = holding("button", host == null ? "path leads" : "u-lines leads", segs);
      pick.id = listId(name, key);
      pick.dataset[host == null ? "folder" : "host"] = key;
      pick.setAttribute("aria-label", host == null ? `Show sessions in ${textOf(whole)}` : `Show agents on host ${host}, ${textOf(whole)}`);
      return pick;
    }
    if (row_id != null) {
      const pick = leading(listId(name, key), row_id, segs);
      pick.className += " u-lines";
      return pick;
    }
    const lines = holding("span", "u-lines", segs);
    if (prefix) lines.replaceChildren(holding("span", "u-prefix", [prefix]), ...lines.children);
    return lines;
  };

  /** @param {List["columns"]} columns @param {List["rows"][number]} row */
  const cellsOf = (columns, row) =>
    columns.map(({ id, align }, index) => {
      const { row_id, cells, whole, prefix, host } = row;
      const segs = cells[index] ?? [];
      const style = `cell u-${id} a-${align}`;
      if (id !== "name" && id !== "folder") return part(id, segs, () => holding("td", style, segs));
      const link = id === "folder" || host != null || row_id != null;
      return part(link ? "link" : id, [id, segs, whole, prefix, row_id, host], () => {
        const node = around("th", style, [nameOf(row, id === "folder", segs)]);
        node.setAttribute("scope", "row");
        // The browser cuts a long name or path: the title keeps it whole.
        node.title = textOf(whole);
        return node;
      });
    });

  /** @param {(List & { showing: Showing | null }) | null} text */
  return (text) => {
    setHidden(at.pane, text === null);
    title(text?.title);
    head(text?.head);
    if (text === null || text.rows.length === 0) {
      rows([]);
      return;
    }
    const { columns, order, showing } = text;
    // A helper or a filtered agent has no button. Tab stops at the first one that does.
    const first = name === "projects" && !showing ? text.rows[0] : text.rows.find(({ row_id, host }) => row_id != null || host != null);
    const layout = columns.map(({ id }) => id);
    rows([
      ...(showing ? [part("trail", showing, () => trail(showing))] : []),
      part("head", [order, columns], () => headings(text)),
      ...text.rows.map((row) => {
        const { key, row_id, cells, whole, prefix, host } = row;
        return linkedRow(key, "tr", "", [layout, cells, whole, prefix, row_id, host], row === first, () => cellsOf(columns, row));
      }),
    ]);
  };
}
