// Writes PAUSES.
import { minuteChart } from "./draw-timeline.js";
import { part, projectTitle, setHidden, textOf } from "./elements.js";
import { COLUMNS } from "./pauses.js";

/** @typedef {import("./elements.js").Elements} Elements */
/** @typedef {import("./view.js").Text} Text */

/** @param {Elements} make @param {Pick<import("./dom.js").Places, "pausesPane" | "pausesTitle" | "pausesHead" | "pauses">} at */
export function drawPauses(make, at) {
  const { keeping, titleIn, titleParts, element, around, holding, headingOf, leading, linkedRow, writeProject } = make;
  const title = titleIn(at.pausesTitle);
  const head = keeping(at.pausesHead);
  const rows = keeping(at.pauses);

  const headings = () =>
    around("tr", "pause", COLUMNS.map(({ id, label, align }) => {
      const sorted = label.endsWith("↓");
      const node = holding("th", `cell p-${id} a-${align}`, headingOf(sorted ? label.slice(0, -1) : label, sorted));
      node.setAttribute("scope", "col");
      if (sorted) node.setAttribute("aria-sort", "descending");
      return node;
    }));

  /** @param {NonNullable<Text["pauses"]>["rows"][number]} row */
  const cellsOf = ({ key, row_id, cells, own }) =>
    COLUMNS.map(({ id, align }, index) => {
      const segs = cells[index] ?? [];
      const link = id === "agent" && row_id !== null;
      const content = id === "project" ? [segs, own] : link ? [segs, row_id] : segs;
      return part(link ? "link" : id, content, () => {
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
    });

  /** @param {Text["pauses"]} text */
  return (text) => {
    setHidden(at.pausesPane, text === null);
    title(text?.title);
    const { rows: shown = [], minutes = null } = text ?? {};
    const sums = titleParts(text?.head ?? []);
    if (shown.length > 0 && minutes) sums.push(part("minutes", minutes, () => minuteChart(make, minutes, "waiting")));
    head(sums);
    const first = shown.find(({ row_id }) => row_id !== null);
    const lines = shown.map((row) => linkedRow(row.key, "tr", "pause", [row.cells, row.own, row.row_id], row === first, () => cellsOf(row)));
    rows(lines.length === 0 ? [] : [part("head", null, headings), ...lines]);
  };
}
