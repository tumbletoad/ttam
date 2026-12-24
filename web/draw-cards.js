// Writes EVENTS, HELPERS and COVERAGE.
import { part, setHidden, textOf } from "./elements.js";

/** @typedef {import("./cells.js").Seg} Seg */
/** @typedef {import("./dom.js").Places} Places */
/** @typedef {import("./elements.js").Elements} Elements */
/** @typedef {import("./view.js").Text} Text */

/** @param {Elements} make @param {Pick<Places, "eventsPane" | "eventsTitle" | "events">} at */
export function drawEvents({ keeping, titleIn, holding, leading, linkedRow }, at) {
  const title = titleIn(at.eventsTitle);
  const items = keeping(at.events);
  /** @param {NonNullable<Text["events"]>["lines"][number]} line */
  const parts = ({ key, row_id, segs: [when, mark, ...what] }) => [
    ...(when === undefined ? [] : [part("when", when, () => holding("span", "e-age", [when]))]),
    ...(mark === undefined ? [] : [part("mark", mark, () => holding("span", "e-mark", [mark]))]),
    part(row_id === null ? "what" : "link", [what, row_id], () => {
      const node = holding("span", "e-what", what);
      if (row_id !== null) node.replaceChildren(leading(`event ${key}`, row_id, what));
      return node;
    }),
  ];
  /** @param {Text["events"]} text */
  return (text) => {
    setHidden(at.eventsPane, text === null);
    title(text?.title);
    const { empty = null, lines = [] } = text ?? {};
    const first = lines.find(({ row_id }) => row_id !== null);
    items(
      empty !== null
        ? [part("empty", empty, () => holding("li", "event empty", [empty]))]
        : lines.map((line) => linkedRow(line.key, "li", "event", line, line === first, () => parts(line))),
    );
  };
}

/** @param {Elements} make @param {Pick<Places, "helpersPane" | "helpersTitle" | "helpers">} at */
export function drawHelpers({ keeping, titleIn, around, holding }, at) {
  const title = titleIn(at.helpersTitle);
  const rows = keeping(at.helpers);
  /** @param {readonly Seg[]} segs Its mark, label, detail, memory and PID. */
  const row = (segs) => {
    const cell = (/** @type {string} */ className, /** @type {number} */ from, to = from + 1) => holding("td", `cell ${className}`, segs.slice(from, to));
    const [named, told] = [cell("h-label", 0, 2), cell("h-detail", 2)];
    // The browser cuts a long label or detail: the title keeps it whole.
    named.title = textOf(segs.slice(1, 2));
    told.title = textOf(segs.slice(2, 3));
    return around("tr", "helper", [named, told, cell("h-mem a-right", 3), cell("h-pid a-right", 4)]);
  };
  /** @param {Text["helpers"]} text */
  return (text) => {
    setHidden(at.helpersPane, text === null);
    title(text?.title);
    rows((text?.lines ?? []).map((segs, index) => part(String(index), segs, () => row(segs))));
  };
}

/** @param {Elements} make @param {Pick<Places, "coveragePane" | "coverageTitle" | "coverage">} at */
export function drawCoverage({ keeping, titleIn, holding }, at) {
  const title = titleIn(at.coverageTitle);
  const notes = keeping(at.coverage);
  /** @param {Text["coverage"]} text */
  return (text) => {
    setHidden(at.coveragePane, text === null);
    title(text?.title);
    notes((text?.lines ?? []).map((line, index) => part(String(index), line, () => holding("li", "note", line))));
  };
}
