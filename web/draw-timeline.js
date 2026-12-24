// Writes TIMELINE, and the chart of the hour's minutes that PAUSES has too.
import { part, setHidden, textOf } from "./elements.js";
import { STRIPS, axis } from "./timeline.js";

/** @typedef {import("./cells.js").Seg} Seg */
/** @typedef {import("./elements.js").Child} Child */
/** @typedef {import("./elements.js").Elements} Elements */
/** @typedef {import("./view.js").Text} Text */
/** @typedef {NonNullable<Text["timeline"]>} Timeline */

/** How many sessions did the same at once in each minute. @param {Elements} make @param {readonly number[]} minutes @param {"working" | "waiting"} state @param {string} [elapsed] */
export function minuteChart({ element, span }, minutes, state, elapsed = "") {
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

/** @param {Elements} make @param {Pick<import("./dom.js").Places, "timelinePane" | "timelineTitle" | "timeline" | "timelineLegend">} at */
export function drawTimeline(make, at) {
  const { keeping, titleIn, element, around, holding, leading, linkedRow } = make;
  const title = titleIn(at.timelineTitle);
  const rows = keeping(at.timeline);
  const legend = keeping(at.timelineLegend);

  /** Each form of a strip or its axis, and in their place what a screen reader says. @param {string} tag @param {{ long: readonly Seg[], full: readonly Seg[], short: readonly Seg[] }} segs @param {string} spoken */
  const strip = (tag, segs, spoken) => {
    const drawn = around("span", "strip", [holding("span", "long", segs.long), holding("span", "full", segs.full), holding("span", "short", segs.short)]);
    drawn.setAttribute("aria-hidden", "true");
    const word = element("span", "visually-hidden");
    word.textContent = spoken;
    return around(tag, "cell t-strip", [drawn, word]);
  };
  /** @param {string} tag @param {readonly Seg[]} value @param {number} index */
  const amount = (tag, value, index) => holding(tag, `cell t-time a-right${index === 2 ? " t-wrote" : ""}`, value);
  /** WORKED, WAITED and WROTE, each with nothing in it where a line has none. @param {string} tag @param {readonly (readonly Seg[])[]} totals */
  const totalsOf = (tag, totals) => totals.map((value, index) => amount(tag, value, index));

  const heading = () => {
    const name = holding("th", "cell t-name", [["AGENT", "dim"]]);
    const heads = totalsOf("th", [[["WORKED", "dim"]], [["WAITED", "dim"]], [["WROTE", "dim"]]]);
    /** @param {number} cells @returns {Seg[]} */
    const axisOf = (cells) => [[axis(cells), "dim"]];
    const ticks = strip("th", { long: axisOf(STRIPS.long), full: axisOf(STRIPS.full), short: axisOf(STRIPS.short) }, "THE LAST HOUR");
    const cells = [name, ticks, ...heads];
    for (const cell of cells) cell.setAttribute("scope", "col");
    return around("tr", "t-head", cells);
  };

  /** The cells of a session, or of the group that the sessions after it belong to. @param {Timeline["lines"][number]} line */
  const cellsOf = ({ key, row_id, name, strip: hour, worked, waited, wrote }) => {
    const cells = [
      part(row_id === null ? "name" : "link", [name, row_id], () => {
        const node = holding("th", "cell t-name", name);
        if (row_id !== null) node.replaceChildren(leading(`timeline ${key}`, row_id, name));
        node.setAttribute("scope", hour === null ? "rowgroup" : "row");
        node.title = textOf(name.slice(1));
        // Not over the totals, which a narrow pane leaves out.
        if (hour === null) node.setAttribute("colspan", "2");
        return node;
      }),
    ];
    if (hour !== null) cells.push(part("strip", hour, () => strip("td", hour, hour.spoken)));
    for (const [index, value] of [worked, waited, wrote].entries()) cells.push(part(String(index), value, () => amount("td", [value], index)));
    return cells;
  };

  /** @param {Timeline} text */
  const total = ({ total: [sessions = [], ...totals], work }) => {
    const name = holding("th", "cell t-name", sessions);
    name.setAttribute("scope", "row");
    name.title = textOf(sessions);
    const chart = [];
    if (work) {
      const elapsed = `At least one session worked for ${work.any}. Two or more worked at once for ${work.together}. `;
      chart.push(minuteChart(make, work.minutes, "working", elapsed.replaceAll("<1s", "less than one second")));
    }
    return around("tr", "t-total", [name, around("td", "cell t-strip", chart), ...totalsOf("td", totals.length === 0 ? [[], [], []] : totals)]);
  };

  /** @param {Text["timeline"]} text */
  return (text) => {
    setHidden(at.timelinePane, text === null);
    title(text?.title);
    /** @type {Child[]} */
    const children = [];
    if (text !== null && text.lines.length > 0) {
      const first = text.lines.find((line) => line.row_id !== null);
      children.push(
        part("head", null, heading),
        ...text.lines.map((line) => linkedRow(line.key, "tr", line.strip === null ? "t-group" : "t-row", line, line === first, () => cellsOf(line))),
        part("total", [text.total, text.work], () => total(text)),
      );
    }
    rows(children);
    legend((text?.legend ?? []).map((segs, index) => part(String(index), segs, () => holding("span", "item", segs))));
  };
}
