// EVENTS, HELPERS and COVERAGE as the terminal writes each of their lines
// (crates/ttam/src/ui/cards.rs, event_segs, helper_segs and coverage_items), before it fits a
// line to its card.
import { age, ageCells, bytes, clean, fixed, plural, seg, shortEffort, shortModel, trim } from "./cells.js";
import { homeName, providerOf, providerRole } from "./agents.js";

/** @typedef {import("./cells.js").Seg} Seg */
/** @typedef {import("./wire.js").Snapshot} Snapshot */
/** @typedef {import("./wire.js").ProviderInfo} ProviderInfo */

/** A card's title: its name in bold, then what it adds. @param {string} name @param {string | null} extra @returns {Seg[]} */
export const cardTitle = (name, extra) => [seg(name, "subtle", "bold"), ...(extra === null ? [] : [seg(` · ${extra}`, "dim")])];

/** The most events a snapshot holds. */
const EVENTS_MAX = 30;

/** The events, newest first. @param {Snapshot} snapshot */
export const newestEvents = (snapshot) => [...snapshot.events].sort((a, b) => b.at_ms - a.at_ms).slice(0, EVENTS_MAX);

/**
 * Each event, newest first: its age, as wide as the widest of them, its mark
 * and what happened, with the model of its row. An event of a kind this page
 * does not know says its message, with a mark of its own.
 * @param {Snapshot} snapshot
 * @param {readonly ProviderInfo[]} providers
 * @param {number} atMs
 * @returns {Seg[][]}
 */
export function eventLines(snapshot, providers, atMs) {
  const events = newestEvents(snapshot);
  const cells = ageCells(events.map((event) => atMs - event.at_ms));
  return events.map((event) => {
    const known = event.kind === "started" || event.kind === "ended" || event.kind === "state";
    const labelled = known && trim(event.label) !== "";
    const label = labelled ? clean(trim(event.label)) : clean(event.message);
    /** @type {[string, string, string | null]} */
    let [mark, role, verb] = ["?", "shade", null];
    if (event.kind === "started") [mark, role, verb] = ["▲", "green", "started"];
    else if (event.kind === "ended") [mark, role, verb] = ["▼", "red", "ended"];
    else if (event.kind === "state") {
      const prefix = `${event.label}: `;
      const rest = event.message.startsWith(prefix) ? trim(event.message.slice(prefix.length)) : "";
      const word = rest !== "" && event.label !== "" ? rest : "changed state";
      [mark, role] = word === "waiting" ? ["◆", "yellow"] : word === "failed" ? ["✗", "red"] : word === "suspended" ? ["‖", "purple"] : ["◇", "dim"];
      verb = clean(word);
    }
    /** @type {Seg[]} */
    const segs = [seg(age(Math.max(atMs - event.at_ms, 0)).padStart(cells), "dim"), seg(` ${mark} `, role)];
    if (event.provider !== null) segs.push(seg(providerOf(providers, event.provider).label, providerRole(event.provider)), seg(" · ", "dim"));
    if (event.model !== null) {
      segs.push(seg(shortModel(event.model), "accent"));
      if (event.effort !== null && trim(event.effort) !== "") segs.push(seg("·", "dim"), seg(shortEffort(event.effort), "accent"));
      segs.push(seg(" · ", "dim"));
    }
    segs.push(seg(label, "text"));
    if (labelled && verb !== null) segs.push(seg(` ${verb}`, "subtle"));
    return segs;
  });
}

/**
 * Each helper's mark, label, detail, memory and PID.
 * @param {Snapshot} snapshot
 * @returns {Seg[][]}
 */
export function helperLines(snapshot) {
  return snapshot.helpers.map((helper) => [
    seg("■ ", helper.provider === null ? "dim" : providerRole(helper.provider)),
    seg(clean(helper.label), "text"),
    seg(clean(helper.detail ?? ""), "dim"),
    seg(bytes(helper.rss_bytes), "soft"),
    seg(String(helper.owner.pid), "faint"),
  ]);
}

/** A severity's rank, its mark and the word a screen reader says for the mark. A severity this page does not know is a gap of its own. */
const SEVERITIES = {
  error: { rank: 0, mark: seg("✗", "red"), spoken: "error" },
  warning: { rank: 1, mark: seg("◐", "yellow"), spoken: "warning" },
  unknown: { rank: 2, mark: seg("?", "shade"), spoken: "unknown severity" },
  info: { rank: 3, mark: seg("○", "dim"), spoken: "note" },
};
/** @param {string} severity */
const severityOf = (severity) => SEVERITIES[severity === "error" || severity === "warning" || severity === "info" ? severity : "unknown"];

/** The collection interval as COVERAGE says it. @param {number} ms */
const intervalText = (ms) => (ms % 1000 === 0 ? `${ms / 1000} s` : `${fixed(ms / 1000, 2)} s`);

/**
 * A note's source as the views name it: a home's source (`codex:codex-work`)
 * by the home's name, while its provider is one the page knows.
 * @param {string} source
 * @param {readonly ProviderInfo[]} providers
 */
function sourceName(source, providers) {
  const colon = source.indexOf(":");
  const id = source.slice(0, colon);
  if (colon < 0 || !providers.some((p) => p.id === id)) return clean(source);
  return homeName(providerOf(providers, id), source.slice(colon + 1));
}

/**
 * COVERAGE: when exits are seen, then every note, gaps first, each with the
 * word for its mark.
 * @param {Snapshot} snapshot
 * @param {readonly ProviderInfo[]} providers
 * @param {number} intervalMs
 * @returns {{ spoken: string, segs: Seg[] }[]}
 */
export function coverageLines(snapshot, providers, intervalMs) {
  const notes = snapshot.diagnostics
    .map((d, index) => ({ d, index }))
    .sort((a, b) => severityOf(a.d.severity).rank - severityOf(b.d.severity).rank || a.index - b.index)
    .map(({ d }) => {
      const { mark, spoken } = severityOf(d.severity);
      return { spoken, segs: [mark, seg(` ${sourceName(d.source, providers)}`, "subtle"), /** @type {Seg} */ (["  "]), seg(clean(d.message), d.severity === "info" ? "dim" : "text")] };
    });
  return [{ spoken: "note", segs: [seg("○ ", "dim"), seg(`exits are detected at the next collection (every ${intervalText(intervalMs)})`, "subtle")] }, ...notes];
}

/** COVERAGE's title, with how many of its notes are gaps. @param {Snapshot} snapshot */
export function coverageTitle(snapshot) {
  const gaps = snapshot.diagnostics.filter((d) => d.severity !== "info").length;
  return cardTitle("COVERAGE", gaps > 0 ? plural(gaps, "gap", "gaps") : null);
}
