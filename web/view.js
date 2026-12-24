// What the page says for a view of the client: its connection state, its
// version, and for the snapshot it holds every pane of the terminal's
// dashboard, dated and aged by the view's clock. The page shows every pane
// whatever the configuration file says, also one the terminal hides by
// default.
import { agentsPane } from "./agents.js";
import { topBar, waitingText } from "./bar.js";
import { cardTitle, coverageLines, coverageTitle, eventLines, helperLines, newestEvents } from "./cards.js";
import { clock, seg } from "./cells.js";
import { detailSections, detailsTitle, offersEnd } from "./details.js";
import { LABELS } from "./end.js";
import { helpSections } from "./help.js";
import { pausesPane } from "./pauses.js";
import { groupUsages, planPane } from "./plan.js";
import { projectsPane } from "./projects.js";
import { resourcesPane } from "./resources.js";
import { NOTHING } from "./selection.js";
import { timelinePane } from "./timeline.js";

/** @typedef {import("./client.js").View} View */
/** @typedef {import("./client.js").Shown} Shown */
/** @typedef {import("./cells.js").Seg} Seg */
/** @typedef {import("./selection.js").Selection} Selection */

/**
 * @typedef {{ title: Seg[], lines: { key: string, row_id: string | null, segs: Seg[] }[], empty: Seg | null }} EventsText `row_id` is the row of AGENTS that a line leads to, or null.
 * @typedef {{ title: Seg[], lines: Seg[][] }} HelpersText
 * @typedef {{ title: Seg[], lines: ReturnType<typeof coverageLines> }} CoverageText
 * @typedef {{ rowId: string, buttons: { label: string, force: boolean } | null, title: Seg[], sections: ReturnType<typeof detailSections> }} DetailsText
 * @typedef {{ title: Seg[], sections: ReturnType<typeof helpSections> }} HelpText
 */

/**
 * @typedef {object} Text
 * @property {string} version
 * @property {Shown} state
 * @property {string} status
 * @property {string} captured Empty with no snapshot.
 * @property {ReturnType<typeof topBar> | null} bar
 * @property {ReturnType<typeof agentsPane> | null} pane
 * @property {ReturnType<typeof planPane> & { live: string } | null} plan `live` says whether live usage is on.
 * @property {DetailsText | null} details Null while no row is chosen.
 * @property {EventsText | null} events
 * @property {ReturnType<typeof timelinePane>} timeline Null without a row.
 * @property {ReturnType<typeof pausesPane>} pauses Null without a row.
 * @property {ReturnType<typeof projectsPane>} projects Null without a row.
 * @property {ReturnType<typeof resourcesPane>} resources Null without a process.
 * @property {HelpersText | null} helpers Null without a helper process.
 * @property {CoverageText | null} coverage
 * @property {HelpText | null} help
 * @property {readonly string[]} ids The agent rows in the table's order, of those that match the filter.
 * @property {readonly string[]} calling Those that `w` goes to: they wait for you, or failed where none waits.
 * @property {string} found How many rows match the filter. Empty without one.
 * @property {boolean} stale Whether the snapshot is older than the setup's bound, as the terminal draws it red.
 */

/** What each list that can be sorted is sorted by. @typedef {{ projects: import("./projects.js").Order, resources: import("./resources.js").Order }} Orders */

/** @type {Record<Shown, string>} */
const STATUS = {
  no_token: "Open the link printed by ttam web.",
  stopped: "ttam web has stopped. Start it again and open the link it prints.",
  unreadable: "An answer came that this page cannot read. Trying again.",
  disconnected: "Could not reach this run of ttam web. Trying again.",
  connecting: "Connecting to ttam web.",
  stale: "Stale: no new snapshot in time.",
  settling: "Live, settling: some figures are not known yet.",
  live: "Live",
};

/**
 * The lines of EVENTS, each of which leads to its row where AGENTS has it.
 * @param {import("./wire.js").Snapshot} snapshot
 * @param {import("./wire.js").Setup} setup
 * @param {number} atMs
 * @param {readonly string[]} ids
 */
function eventsOf(snapshot, setup, atMs, ids) {
  const events = newestEvents(snapshot);
  return eventLines(snapshot, setup.providers, atMs).map((segs, index) => {
    const { row_id, at_ms } = /** @type {import("./wire.js").Event} */ (events[index]);
    // A session has at most one event in a pass. The demo makes each time
    // anew at the same age.
    const at = setup.demo ? snapshot.captured_at_ms - at_ms : at_ms;
    return { key: `${row_id} ${at}`, row_id: row_id !== null && ids.includes(row_id) ? row_id : null, segs };
  });
}

/**
 * The choice changes only DETAILS and the marks on the rows.
 * @param {View} view @param {import("./agents.js").Table} table
 * @param {string | null} id @returns {DetailsText | null}
 */
export function detailsOf(view, table, id) {
  const { setup, line, now_ms } = view;
  if (id === null || line === null || setup === null) return null;
  const index = table.snapshot.agents.findIndex((agent) => agent.row_id === id);
  const chosen = table.snapshot.agents[index];
  if (chosen === undefined || !table.found.has(index)) return null;
  // A slow pass can turn even a settling snapshot stale. Only a settled one offers End.
  const canEnd = (view.state === "live" || view.state === "stale") && !line.settling && offersEnd(chosen);
  const buttons = view.actions ? { label: canEnd ? LABELS.end : LABELS.check, force: canEnd && setup.graceful } : null;
  return { rowId: chosen.row_id, buttons, title: detailsTitle(chosen), sections: detailSections(table, index, setup, now_ms) };
}

/**
 * @param {View} view
 * @param {(ms: number) => number} offsetMinutes The local time's offset from UTC at an instant.
 * @param {Selection} [selection]
 * @param {boolean} [still] Whether nothing moves on its own, as under reduced motion.
 * @param {{ timeline?: boolean, pauses?: boolean, projects?: boolean, project?: string | null, resources?: boolean, host?: string | null, order?: Partial<Orders>, filter?: string }} [asked] Which of these panes show more than their title, what the lists are sorted by, and the words that AGENTS is filtered by.
 * @returns {Text}
 */
export function present(view, offsetMinutes, selection = NOTHING, still = false, asked = {}) {
  const { setup, line, now_ms } = view;
  let version = "";
  if (setup !== null) {
    const { version: number, build } = setup.hello;
    version = `ttam ${number}${build === null ? "" : ` (${build})`}${setup.demo ? ", demo" : ""}`;
  }
  // The status says what the pass waits for, also before the first snapshot.
  const waiting = view.waiting ? ` The pass is ${waitingText(view.waiting, now_ms)}.` : "";
  /** @type {Text} */
  const text = { version, state: view.state, status: `${STATUS[view.state]}${waiting}`, captured: "", bar: null, pane: null, plan: null, details: null, events: null, timeline: null, pauses: null, projects: null, resources: null, helpers: null, coverage: null, help: null, ids: [], calling: [], found: "", stale: false };
  if (setup !== null) text.help = { title: cardTitle("HELP", null), sections: helpSections(setup.legend) };
  if (line === null || setup === null) return text;
  const { snapshot } = line;
  const collected = snapshot.generation > 0;
  const plan = collected ? { ...planPane(snapshot, setup.providers, now_ms), live: setup.live_usage } : null;
  const pane = agentsPane(snapshot, setup, now_ms, still, groupUsages(snapshot, setup.providers, now_ms), asked.filter);
  const ids = pane.rows.flatMap((row) => (row.kind === "agent" && row.found ? [row.row_id] : []));
  const shownAs = (/** @type {string} */ shown) => pane.rows.flatMap((row) => (row.kind === "agent" && row.found && row.shown === shown ? [row.row_id] : []));
  const calls = shownAs("waiting");
  return {
    ...text,
    captured: `Snapshot of ${clock(snapshot.captured_at_ms, offsetMinutes)}`,
    bar: topBar(pane.table, setup, now_ms, offsetMinutes, view.waiting ?? null),
    pane,
    plan,
    details: detailsOf(view, pane.table, selection.chosen),
    events: collected ? { title: cardTitle("EVENTS", null), lines: eventsOf(snapshot, setup, now_ms, ids), empty: snapshot.events.length === 0 ? seg("No starts or exits since TTAM opened.", "shade") : null } : null,
    timeline: timelinePane(pane.table, asked.timeline === true),
    pauses: pausesPane(pane.table, setup, asked.pauses === true),
    projects: projectsPane(pane.table, setup.home, now_ms, asked.order?.projects, asked.projects === true, asked.projects ? asked.project : null),
    resources: collected ? resourcesPane(pane.table, setup.home, now_ms, asked.order?.resources, asked.resources === true, asked.host) : null,
    helpers: collected && snapshot.helpers.length > 0 ? { title: cardTitle("HELPERS", "not counted as agents"), lines: helperLines(snapshot) } : null,
    coverage: collected ? { title: coverageTitle(snapshot), lines: coverageLines(snapshot, setup.providers, setup.interval_ms) } : null,
    ids,
    found: pane.found ?? "",
    calling: calls.length > 0 ? calls : shownAs("failed"),
    stale: collected && now_ms - snapshot.captured_at_ms > setup.stale_after_ms,
  };
}
