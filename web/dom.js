// Writes what view.js says into the page as elements and text, never as
// HTML. Each pane has its place in a draw-*.js.
import { drawAgents } from "./draw-agents.js";
import { drawCoverage, drawEvents, drawHelpers } from "./draw-cards.js";
import { drawDetails, drawHelp } from "./draw-details.js";
import { drawList } from "./draw-lists.js";
import { drawPauses } from "./draw-pauses.js";
import { drawPlan } from "./draw-plan.js";
import { drawTimeline } from "./draw-timeline.js";
import { elementsOf, part } from "./elements.js";

/** @typedef {import("./selection.js").Selection} Selection */
/** @typedef {import("./view.js").Text} Text */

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

/**
 * @param {Pick<Document, "createElement" | "activeElement">} doc
 * @param {Places} at
 */
export function createDom(doc, at) {
  const make = elementsOf(doc);
  /** One side of the top bar. @param {HTMLElement} parent */
  const barSide = (parent) => {
    const fill = make.keeping(parent);
    return (/** @type {NonNullable<Text["bar"]>["left"]} */ items = []) =>
      fill(
        items.map((item) =>
          part(item.key, item.segs, () => {
            const node = make.holding("span", "item", item.segs);
            node.dataset["key"] = item.key;
            return node;
          }),
        ),
      );
  };
  const [left, right] = [barSide(at.barLeft), barSide(at.barRight)];
  const agents = drawAgents(make, at);
  const plan = drawPlan(make, at);
  const details = drawDetails(make, at);
  const events = drawEvents(make, at);
  const helpers = drawHelpers(make, at);
  const coverage = drawCoverage(make, at);
  const timeline = drawTimeline(make, at);
  const pauses = drawPauses(make, at);
  const projects = drawList(make, "projects", { pane: at.projectsPane, title: at.projectsTitle, head: at.projectsHead, rows: at.projects });
  const resources = drawList(make, "resources", { pane: at.resourcesPane, title: at.resourcesTitle, head: at.resourcesHead, rows: at.resources });
  const help = drawHelp(make, at);

  return {
    /**
     * @param {Text} text
     * @param {Selection} selection
     * @param {ReadonlySet<string>} [open] The keys of the PLAN blocks open to their account's details.
     */
    render(text, selection, open = new Set()) {
      left(text.bar?.left);
      right(text.bar?.right);
      agents.show(text, selection);
      plan.show(text.plan, open);
      details(text.details);
      events(text.events);
      helpers(text.helpers);
      coverage(text.coverage);
      timeline(text.timeline);
      pauses(text.pauses);
      projects(text.projects);
      resources(text.resources);
      help(text.help);
    },
    /**
     * While the rows are the same, only the old and new picks and Tab stops can change.
     * @param {Selection} before @param {Selection} selection @param {readonly string[]} order
     * @param {Text["details"]} shown
     */
    select(before, selection, order, shown) {
      agents.select(before, selection, order);
      details(shown);
    },
    row: agents.row,
    rememberBlock: plan.remember,
  };
}
