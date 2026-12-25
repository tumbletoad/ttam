// The page's entry: it starts the client on the real window and writes what
// view.js says into index.html's elements, as text only. The 1 s tick renders
// the same text again, so an element changes only when its text does: a
// screen reader then announces the status once per change. Choosing a row
// stays in this page's memory. A person can also end the chosen row's
// session: end.js decides, this file shows and sends.
import { createDom } from "./dom.js";
import { listId } from "./draw-lists.js";
import * as end from "./end.js";
import { startPage } from "./page.js";
import { NOTHING, afterKey, afterPick, goOn, nextCalling, settle, stepped, tabStop } from "./selection.js";
import { detailsOf, present } from "./view.js";

/** @typedef {import("./client.js").View} View */

/** @param {string} id */
function element(id) {
  const found = document.getElementById(id);
  if (found === null) throw new Error(`index.html has no #${id}`);
  return found;
}

const version = element("version");
const status = element("status");
const captured = element("captured");
const notice = element("notice");
const agents = element("agents");
const pane = element("agents-pane");
/** @param {string} id */
const button = (id) => /** @type {HTMLButtonElement} */ (element(id));
const endOpen = button("end-open");
const endForce = button("end-force");
const draw = createDom(document, {
  barLeft: element("bar-left"),
  barRight: element("bar-right"),
  agents,
  pane,
  planPane: element("plan-pane"),
  plan: element("plan"),
  detailsPane: element("details-pane"),
  detailsTitle: element("details-heading"),
  details: element("details"),
  endActions: element("end-actions"),
  endOpen,
  endForce,
  eventsPane: element("events-pane"),
  eventsTitle: element("events-heading"),
  events: element("events"),
  timelinePane: element("timeline-pane"),
  timelineTitle: element("timeline-heading"),
  timeline: element("timeline"),
  timelineLegend: element("timeline-legend"),
  pausesPane: element("pauses-pane"),
  pausesTitle: element("pauses-heading"),
  pausesHead: element("pauses-head"),
  pauses: element("pauses"),
  projectsPane: element("projects-pane"),
  projectsTitle: element("projects-heading"),
  projectsHead: element("projects-head"),
  projects: element("projects"),
  resourcesPane: element("resources-pane"),
  resourcesTitle: element("resources-heading"),
  resourcesHead: element("resources-head"),
  resources: element("resources"),
  helpersPane: element("helpers-pane"),
  helpersTitle: element("helpers-heading"),
  helpers: element("helpers"),
  coveragePane: element("coverage-pane"),
  coverageTitle: element("coverage-heading"),
  coverage: element("coverage"),
  helpPane: element("help-pane"),
  helpTitle: element("help-heading"),
  help: element("help"),
});

/** @param {HTMLElement} node @param {string} text */
function write(node, text) {
  if (node.textContent !== text) node.textContent = text;
}

const endMessage = element("end-message");
const dialog = /** @type {HTMLDialogElement} */ (element("end-dialog"));
const endHeading = element("end-heading");
const endNote = element("end-note");
const endFacts = element("end-facts");
const endCancel = button("end-cancel");
const endWait = element("end-wait");
endForce.textContent = end.LABELS.force;
endCancel.textContent = end.LABELS.cancel;

const still = matchMedia("(prefers-reduced-motion: reduce)");
const hour = /** @type {HTMLDetailsElement} */ (element("timeline-details"));
const pauses = /** @type {HTMLDetailsElement} */ (element("pauses-details"));
const projects = /** @type {HTMLDetailsElement} */ (element("projects-details"));
const uses = /** @type {HTMLDetailsElement} */ (element("resources-details"));
const filter = /** @type {HTMLInputElement} */ (element("filter"));
const filterFound = element("filter-found");
const filterClear = button("filter-clear");
const detailsPane = element("details-pane");
// A disappearing list can hand the keys to the filter while the reader is
// elsewhere. The filter can come into view by itself as the page shrinks.
let parkedFilter = false;

/** @type {View | null} */
let held = null;
/** @type {{ view: View, table: import("./agents.js").Table } | null} */
let drawn = null;
let selection = NOTHING;
/** @type {readonly string[]} */
let ids = [];
/** @type {readonly string[]} */
let calling = [];
/** @type {import("./view.js").Orders} */
let order = { projects: "worked", resources: "cpu" };
/** The chosen folder and host, null in each overview. @type {{ projects: string | null, resources: string | null }} */
const picked = { projects: null, resources: null };
/** The PLAN blocks open to their account's details, by their keys. @type {Set<string>} */
const open = new Set();

function render() {
  const view = held;
  if (view === null) return;
  // Only the last render's time stays measured, for a check to read.
  performance.clearMeasures("render");
  const began = performance.now();
  const text = present(view, (ms) => -new Date(ms).getTimezoneOffset(), selection, still.matches, { timeline: hour.open, pauses: pauses.open, projects: projects.open, project: picked.projects, resources: uses.open, host: picked.resources, order, filter: filter.value });
  const before = ids;
  ({ ids, calling } = text);
  selection = settle(selection, ids);
  picked.projects = text.projects?.showing?.key ?? null;
  picked.resources = text.resources?.showing?.key ?? null;
  write(version, text.version);
  status.dataset["status"] = text.state;
  write(status, text.status);
  write(captured, text.captured);
  write(filterFound, text.found);
  filterClear.hidden = filter.value === "";
  if (calling.length > 0) write(notice, "");
  const focus = document.activeElement;
  const [kept, row, list] = [onSessions(), rowOf(focus), listOf(focus)];
  const listed = buttonsOf(list);
  const onPlan = focus?.classList.contains("b-head");
  const seen = (kept || list !== null || onPlan || (focus === filter && !parkedFilter)) && following(focus === list);
  draw.render(text, selection, open);
  drawn = text.pane === null ? null : { view, table: text.pane.table };
  const snapshot = view.line?.snapshot;
  act(view.actions ? end.rows(ending, snapshot?.agents.map((agent) => agent.row_id) ?? [], snapshot?.homes ?? []) : end.withdrawn(ending));
  performance.measure("render", { start: began });
  if (kept && !agents.contains(document.activeElement)) toRow(row === null ? tabStop(selection, ids) : goOn(row, before, ids), seen);
  const lostPlan = onPlan && document.activeElement === document.body && text.plan?.blocks.length === 0;
  let lostList = list?.hasAttribute("hidden") === true;
  if (list !== null && !lostList && focus?.isConnected === false) {
    // A link may have disappeared or changed its label.
    const button = nextButton(list, focus.id, listed);
    if (button === null) lostList = true;
    else button.focus({ preventScroll: true });
  }
  if (lostPlan || lostList) focusFilter(seen);
  // The one place that scrolls after a render: the focus can be on another line
  // now, and new lines above it push it down.
  if (seen && document.activeElement !== list && !inView()) intoView();
}
/** @param {Element | null} focus */
const listOf = (focus) => focus?.closest("#events-pane, .pane[tabindex]") ?? null;
/** The buttons of a pane, by their ids. @param {Element | null} list */
const buttonsOf = (list) => [...(list?.querySelectorAll("button") ?? [])].map((button) => button.id);

/** @param {Element} list @param {string} id @param {readonly string[]} before */
function nextButton(list, id, before) {
  const next = goOn(id, before, buttonsOf(list));
  return next === null ? list.querySelector("summary") : document.getElementById(next);
}

still.addEventListener("change", () => render());
for (const pane of [hour, pauses, projects, uses]) pane.addEventListener("toggle", () => render());

// Focusing the empty message when the reader is below the table disturbs
// the browser's scroll anchor. Leave focus on the page in that case.
let waitingForRow = false;
let messageY = 0;
for (const event of ["focusin", "pointerdown"]) document.addEventListener(event, () => (waitingForRow = false));

function onSessions() {
  const focus = document.activeElement;
  return rowOf(focus) !== null || (focus !== null && focus === draw.row(null))
    || (waitingForRow && focus === document.body);
}
/** @param {string | null} id @param {boolean} [seen] */
function toRow(id, seen = true) {
  const row = draw.row(id);
  if (row === null || (id === null && !seen)) {
    focusPage();
    waitingForRow = true;
    return;
  }
  if (id === null) row.tabIndex = -1;
  row.focus({ preventScroll: true });
  if (id === null) messageY = scrollY;
}
// A click on a message should not take the reader to a session on refresh.
agents.addEventListener("focusout", ({ target }) => {
  if (target instanceof HTMLElement && target === draw.row(null) && document.activeElement !== target) target.removeAttribute("tabindex");
});

/** The agent row an event happened in. @param {EventTarget | null} target */
function rowOf(target) {
  const row = target instanceof Element ? target.closest("[data-row-id]") : null;
  return row instanceof HTMLElement ? row.dataset["rowId"] ?? null : null;
}

/** @param {import("./selection.js").Selection} next */
function select(next) {
  const before = selection;
  selection = next;
  // A new view can be waiting for a press to end. In that case settle the
  // choice against its rows and check any action in progress as usual.
  if (drawn === null || drawn.view !== held) return render();
  draw.select(before, selection, ids, detailsOf(drawn.view, drawn.table, selection.chosen));
}

/**
 * Chooses, and is the one place that says what is in the window after that:
 * - `details`: all of DETAILS, or its start where it is higher than the
 *   window, and the row too where both have room;
 * - `both`: the row, with as much of DETAILS as has room;
 * - `row`: the row alone, for the keys that go over the rows.
 * @param {import("./selection.js").Selection} next @param {"details" | "both" | "row"} shows
 */
function choose(next, shows) {
  select(next);
  const row = next.focus === null ? null : draw.row(next.focus);
  if (row === null) return;
  row.focus({ preventScroll: true });
  // Each comes into view in this order, and the last one stays there: its
  // start, where it is higher than the window.
  const parts = { details: [row, detailsPane], both: [detailsPane, row], row: [row] }[shows];
  for (const part of parts) part.scrollIntoView({ block: "nearest" });
}

let noticeEnds = 0;
// `w` works from anywhere on the page, as in the terminal, and says so where
// no session waits or failed.
document.addEventListener("keydown", (event) => {
  if (event.key !== "w" || event.altKey || event.ctrlKey || event.metaKey || dialog.open || event.target === filter) return;
  const next = nextCalling(selection, ids, calling);
  if (next === null) {
    write(notice, `No ${filter.value.trim() === "" ? "session" : "match"} is shown waiting or failed.`);
    clearTimeout(noticeEnds);
    noticeEnds = setTimeout(() => write(notice, ""), 5000);
    return;
  }
  choose(next, "details");
});

/** @param {boolean} seen */
function focusFilter(seen) {
  parkedFilter = !seen;
  filter.focus({ preventScroll: true });
}

function focusPage() {
  if (document.activeElement === document.body) return;
  // Tab goes on from what last had the focus, also after a blur, so the page
  // itself takes it once.
  document.body.tabIndex = -1;
  document.body.focus({ preventScroll: true });
  document.body.removeAttribute("tabindex");
}

/** @param {Element | null | undefined} target */
function refocus(target) {
  if (!(target instanceof HTMLElement)) return false;
  target.focus({ preventScroll: true });
  return document.activeElement === target;
}

/** EVENTS and PLAN have no summary to return to. Follow the same
 * neighbour as a refresh while reading the pane.
 * @param {Element} focus @param {Element | null} list
 */
function rememberControl(focus, list) {
  if (list?.id === "events-pane") {
    const before = buttonsOf(list);
    return () => nextButton(list, focus.id, before);
  }
  return draw.rememberBlock(focus) ?? (() => focus.isConnected ? focus : document.getElementById(focus.id));
}

/** A refresh can replace a control, remove just its line or hide its whole list. */
function rememberPlace() {
  const focus = onSessions() ? null : document.activeElement;
  const list = listOf(focus);
  const control = focus && rememberControl(focus, list);
  const seen = following(list !== null && focus === list);
  const y = scrollY;
  return () => {
    if (focus === null) toRow(tabStop(selection, ids), seen);
    else if (focus === document.body) focusPage();
    else if (!refocus(control?.()) && !refocus(list?.querySelector("summary"))) {
      if (pane.hidden) focusPage();
      else focusFilter(seen);
    }
    scrollTo(scrollX, y);
    if (seen && (document.activeElement === draw.row(null) || !inView(document.activeElement === list))) intoView();
  };
}

/** @param {boolean} [paneFocused] */
function following(paneFocused = false) {
  // A scroll to the top can leave the short message in view.
  if (waitingForRow || (document.activeElement === draw.row(null) && messageY !== scrollY)) return false;
  return inView(paneFocused);
}

/**
 * Is the whole focused line in view? For a pane itself, any visible part
 * counts, since a click can focus a pane taller than the window.
 * @param {boolean} [paneFocused]
 */
function inView(paneFocused = false) {
  const { top, bottom } = (document.activeElement ?? document.body).getBoundingClientRect();
  return paneFocused ? bottom > 0 && top < innerHeight : top > -1 && bottom < innerHeight + 1;
}
function intoView() {
  if (document.activeElement === filter) pane.scrollIntoView();
  else document.activeElement?.scrollIntoView({ block: "nearest" });
  if (document.activeElement === draw.row(null)) messageY = scrollY;
}

/** The session that a line of EVENTS, TIMELINE, PAUSES, PROJECTS or RESOURCES led to last, and that line's button. @type {{ row: string, line: string } | null} */
let led = null;

/**
 * A pane that shows its title until it is asked for: `key` opens it with the
 * focus on it, as in the terminal, and `key` or Escape closes it with the page
 * as it was: what had the focus, or else the sessions if a row did, and how far
 * down.
 * @param {string} key @param {string} name
 */
function opensOnKey(key, name) {
  const details = /** @type {HTMLDetailsElement} */ (element(`${name}-details`));
  const pane = element(`${name}-pane`);
  /** @type {(() => void) | null} */
  let back = null;
  // Whoever closes it by hand stays where they are.
  details.addEventListener("toggle", () => {
    if (!details.open) back = null;
  });
  document.addEventListener("keydown", (event) => {
    // Closing one pane can give the focus back to another, for which the
    // same key was not meant.
    if (event.defaultPrevented || event.altKey || event.ctrlKey || event.metaKey || event.repeat || dialog.open || pane.hidden || event.target === filter) return;
    // A click on its text gives the pane the focus.
    const reading = details.open && pane.contains(document.activeElement);
    if (event.key !== key && !(event.key === "Escape" && reading)) return;
    event.preventDefault();
    if ((name === "projects" || name === "resources") && event.key === "Escape" && picked[name] !== null) {
      showList(name, null);
      return;
    }
    if (!details.open) {
      back = rememberPlace();
      details.open = true;
      render();
      element(`${name}-head`).focus({ preventScroll: true });
      pane.scrollIntoView();
      return;
    }
    // From the session that one of its lines led to, `key` goes back to it,
    // and from there Escape to the session.
    const line = led !== null && led.row === rowOf(document.activeElement) ? document.getElementById(led.line) : null;
    if (line !== null && pane.contains(line)) {
      back = rememberPlace();
      line.focus();
      return;
    }
    // Whoever went on from it to another place stays there.
    details.open = false;
    if (reading) back?.();
  });
}
opensOnKey("?", "help");
opensOnKey("t", "timeline");
opensOnKey("W", "pauses");
opensOnKey("P", "projects");
opensOnKey("R", "resources");
for (const list of ["projects", "resources"]) {
  element(list).addEventListener("click", (event) => {
    const chosen = event.target instanceof Element ? event.target.closest("[data-order]") : null;
    if (!(chosen instanceof HTMLElement)) return;
    order = { ...order, [list]: chosen.dataset["order"] };
    render();
  });
}

// A tap can replace the selection's range without changing the text.
// Measure between pointer events. A click rounds down fractional coordinates.
let pressPoint = { x: 0, y: 0 };
let pressDistance = 0;
addEventListener("pointerdown", ({ clientX, clientY }) => {
  pressPoint = { x: clientX, y: clientY };
  pressDistance = 0;
});
addEventListener("pointerup", ({ clientX, clientY }) => {
  pressDistance = Math.hypot(clientX - pressPoint.x, clientY - pressPoint.y);
});

/** @param {MouseEvent} event */
function dragged(event) {
  if (event.detail === 0 || !(event.target instanceof Element) || event.target.closest("button")) return false;
  return pressDistance > 4 && getSelection()?.isCollapsed === false;
}

/** Enter a folder or host, or go back to its row even if it has moved. @param {keyof typeof picked} name @param {string | null} key */
function showList(name, key) {
  const prior = picked[name];
  const target = key === null && prior !== null ? listId(name, prior) : `all-${name}`;
  picked[name] = key;
  render();
  const next = document.getElementById(target) ?? element(`${name}-head`);
  next.focus({ preventScroll: true });
  next.scrollIntoView({ block: "nearest" });
}

/**
 * Arrow keys go from one button to the next. Enter, Space or a click opens
 * that session, folder or host.
 * @param {string} name
 */
function leads(name) {
  const rows = element(name);
  element(`${name}-pane`).addEventListener("keydown", (event) => {
    if (event.altKey || event.ctrlKey || event.metaKey) return;
    const buttons = [...rows.querySelectorAll("button")].filter((button) => button.classList.contains("leads"));
    const next = stepped(buttons.findIndex((button) => button === document.activeElement), buttons.length, event.key);
    if (next === null) return;
    event.preventDefault();
    buttons[next]?.focus();
  });
  rows.addEventListener("click", (event) => {
    if ((name === "projects" || name === "resources") && event.target instanceof Element && event.target.closest(`#all-${name}`)) return showList(name, null);
    const button = event.target instanceof Element ? event.target.closest("tr, li")?.querySelector("button.leads") : null;
    if (!(button instanceof HTMLElement) || dragged(event)) return;
    const folder = button.dataset["folder"];
    if (folder !== undefined) return showList("projects", folder);
    const host = button.dataset["host"];
    if (host !== undefined) return showList("resources", host);
    const row = button.dataset["row"];
    if (row === undefined) return;
    led = { row, line: button.id };
    choose({ focus: row, chosen: row }, event.detail > 0 ? "details" : "both");
  });
}
leads("events");
leads("timeline");
leads("pauses");
leads("projects");
leads("resources");

/** Clears the filter. The keys go from it to the sessions, and from anywhere else nowhere. */
function clearFilter() {
  const from = document.activeElement;
  const seen = inView();
  filter.value = "";
  render();
  if (from === filter || from === filterClear) toRow(tabStop(selection, ids));
  if (seen) intoView();
}
filter.addEventListener("blur", () => {
  // Switching tabs can blur the field without moving the focus in this page.
  if (document.activeElement !== filter) parkedFilter = false;
});
filter.addEventListener("click", () => { parkedFilter = false; });
filter.addEventListener("input", () => {
  if (parkedFilter) pane.scrollIntoView();
  parkedFilter = false;
  render();
});
// What it finds stands below it, where a phone's keyboard can be. A browser
// brings no more than the field itself into view, without its outline.
filter.addEventListener("focus", () => {
  if (parkedFilter) return;
  const { top } = filter.getBoundingClientRect();
  if (top < 4 || top > innerHeight / 2) pane.scrollIntoView();
});
filterClear.addEventListener("click", () => clearFilter());
filter.addEventListener("keydown", (event) => {
  if (event.key !== "Enter" && event.key !== "ArrowDown") return;
  if (event.isComposing || event.shiftKey || event.altKey || event.ctrlKey || event.metaKey) return;
  const first = tabStop(selection, ids);
  if (first === null) return;
  event.preventDefault();
  draw.row(first)?.focus();
});
// As in the terminal, Escape clears the filter before it hides DETAILS.
document.addEventListener("keydown", (event) => {
  if (event.defaultPrevented || event.altKey || event.ctrlKey || event.metaKey || event.isComposing || dialog.open || pane.hidden) return;
  if (event.key === "/" && event.target !== filter) {
    event.preventDefault();
    filter.select();
  } else if (event.key === "Escape" && (filter.value !== "" || event.target === filter)) {
    event.preventDefault();
    clearFilter();
  }
});
agents.addEventListener("keydown", (event) => {
  if (event.altKey || event.ctrlKey || event.metaKey || (event.key === "Escape" && filter.value !== "")) return;
  const from = rowOf(event.target);
  if (from === null) return;
  const next = afterKey({ ...selection, focus: from }, ids, event.key);
  if (next === null) return;
  event.preventDefault();
  choose(next, selection.chosen === null && next.chosen !== null ? "both" : "row");
});
agents.addEventListener("click", (event) => {
  const id = rowOf(event.target);
  if (id !== null && !dragged(event)) choose(afterPick(selection, id), "details");
});
// A block opens and closes by a click or tap anywhere outside its details,
// whose text stays free to select, and by its head's button from the
// keyboard.
element("plan").addEventListener("click", (event) => {
  const target = event.target instanceof Element ? event.target : null;
  const block = target?.closest("[data-block]");
  if (!(block instanceof HTMLElement) || target?.closest(".b-details") || dragged(event)) return;
  const key = block.dataset["block"] ?? "";
  if (!open.delete(key)) open.add(key);
  render();
});
agents.addEventListener("focusin", (event) => {
  const id = rowOf(event.target);
  if (id !== null && id !== selection.focus) select({ ...selection, focus: id });
});

/** @type {end.State} */
let ending = end.IDLE;
/** The link the action under way was pressed under. @type {import("./token.js").Access | null} */
let under = null;
/** The button the dialog gives the focus back to. @type {HTMLButtonElement} */
let opener = endOpen;
/** The dialog's confirm button while the dialog is ready. @type {HTMLButtonElement | null} */
let endConfirm = null;
/** Stops hearing the page's presses for the confirm button that just went. */
let endPresses = () => {};

/**
 * Takes a step of end.js: shows what it says and does with the dialog, and
 * gives back what it sends.
 * @param {end.Step} step
 */
function act(step) {
  ending = step.state;
  if (step.message !== undefined) {
    write(endMessage, step.message.text);
    endMessage.dataset["role"] = step.message.role;
  }
  if (step.dialog === "open" && ending.kind === "open") show(ending.offer);
  if (step.dialog === "close") {
    if (dialog.open) dialog.close();
    if (opener.checkVisibility()) opener.focus();
    else if (opener === endForce && endOpen.checkVisibility()) endOpen.focus();
  }
  const dwell = step.dwell;
  if (dwell !== undefined) setTimeout(() => act(end.dwelt(ending, dwell)), end.DWELL_MS);
  const offering = String(ending.kind === "offering");
  for (const node of [endOpen, endForce]) if (node.getAttribute("aria-busy") !== offering) node.setAttribute("aria-busy", offering);
  placeConfirm(end.ready(ending));
  return step.send;
}

/**
 * Puts a new confirm button in the place of its stand-in once the dialog is
 * ready, and the stand-in back once it is not. Only an activation that began
 * on this very button confirms.
 * @param {boolean} ready
 */
function placeConfirm(ready) {
  if (ready === (endConfirm !== null)) return;
  if (endConfirm !== null) {
    endConfirm.replaceWith(endWait);
    endConfirm = null;
    endPresses();
    return;
  }
  const made = document.createElement("button");
  made.type = "button";
  made.id = "end-confirm";
  made.textContent = endWait.textContent;
  made.dataset["forced"] = endWait.dataset["forced"] ?? "false";
  // A tap's click goes to whatever is under the finger when it lifts, so a
  // pointer's click counts only when that pointer went down on this button.
  // Every press on the page is heard while the button exists, so that a
  // pointer that pressed it once and presses elsewhere later counts no more.
  /** @type {Set<number>} */
  let down = new Set();
  /** @param {PointerEvent} event */
  const press = (event) => (down = end.pressed(down, event.pointerId, event.target === made));
  document.addEventListener("pointerdown", press, true);
  endPresses = () => document.removeEventListener("pointerdown", press, true);
  made.addEventListener("pointercancel", (event) => (down = end.pressed(down, event.pointerId, false)));
  // A repeated Enter clicks the focused button and a repeated Space arms it,
  // so a key held since before the focus came here activates nothing.
  made.addEventListener("keydown", (event) => {
    if (event.repeat && (event.key === "Enter" || event.key === " ")) event.preventDefault();
  });
  made.addEventListener("click", (event) => {
    if (event.target !== made) return;
    const began = end.began(event, down);
    // A click uses up its own pointer's press, and no other's.
    if (event.pointerId !== undefined) down = end.pressed(down, event.pointerId, false);
    if (!began) return;
    const link = under;
    const send = act(end.confirm(ending));
    if (send === undefined || link === null) return;
    void page.act(send.path, send.body, link).then((sent) => act(end.settled(ending, end.heardOutcome(sent))));
  });
  endWait.replaceWith(made);
  endConfirm = made;
}

/** The dialog of `offer`, whose confirm button comes once it has been seen for the dwell. @param {end.EndOffer} offer */
function show(offer) {
  const setup = held?.setup;
  if (setup == null) return;
  const text = end.dialogText(offer, setup);
  endHeading.textContent = text.heading;
  endNote.hidden = text.note === null;
  endNote.textContent = text.note ?? "";
  endFacts.replaceChildren(
    ...text.facts.flatMap(([label, value, [role, ...flags]]) => {
      const term = document.createElement("dt");
      term.textContent = label;
      const detail = document.createElement("dd");
      const span = document.createElement("span");
      span.textContent = value;
      const provider = role?.startsWith("provider-") ? role.slice("provider-".length) : null;
      span.className = [provider === null ? `r-${role}` : "r-provider", ...flags].join(" ");
      if (provider !== null) span.dataset["provider"] = provider;
      detail.append(span);
      return [term, detail];
    }),
  );
  endWait.textContent = text.confirm;
  endWait.dataset["forced"] = String(offer.forced);
  dialog.showModal();
  endCancel.focus();
  painted(offer);
}

/**
 * Tells end.js once the dialog of `offer` has been painted on a visible
 * page: two frames after now, which a hidden page does not draw.
 * @param {end.EndOffer} offer
 */
function painted(offer) {
  requestAnimationFrame(() =>
    requestAnimationFrame(() => {
      if (document.visibilityState === "visible") act(end.seen(ending, offer));
    }),
  );
}

document.addEventListener("visibilitychange", () => {
  if (document.visibilityState !== "visible") act(end.hidden(ending));
  else if (ending.kind === "open") painted(ending.offer);
});

/** A press of an opener. @param {HTMLButtonElement} pressed @param {boolean} force */
function press(pressed, force) {
  const link = page.link();
  const chosen = held?.line?.snapshot.agents.find((agent) => agent.row_id === selection.chosen);
  if (link === null || chosen === undefined) return;
  /** @type {end.Target} */
  const target = { rowId: chosen.row_id, homeId: chosen.home_id, owner: chosen.owner, force };
  const send = act(end.press(ending, target));
  if (send === undefined) return;
  opener = pressed;
  under = link;
  void page.act(send.path, send.body, link).then((sent) => act(end.answered(ending, target, end.heardOffer(sent), selection.chosen)));
}

endOpen.addEventListener("click", () => press(endOpen, false));
endForce.addEventListener("click", () => press(endForce, true));
endCancel.addEventListener("click", () => act(end.cancel(ending)));
// Escape closes the dialog before this hears of it.
dialog.addEventListener("close", () => act(end.cancel(ending)));

/**
 * When the pointer or the Space key went down that is still down. A browser
 * makes a click of a press only where it ends on what it began on, so what is
 * new waits for the release: the next tick draws it. A release that no event
 * tells, as on a scrollbar, counts after `PRESS_MS`.
 */
let pressed = -Infinity;
const PRESS_MS = 3000;
const release = () => setTimeout(() => (pressed = -Infinity));
addEventListener("pointerdown", () => (pressed = performance.now()));
addEventListener("keydown", (event) => {
  if (event.key === " " && !event.repeat) pressed = performance.now();
});
for (const type of ["pointerup", "pointercancel", "keyup", "blur"]) addEventListener(type, release);

const page = startPage(window, (view) => {
  held = view;
  // What the dialog offers and what a run before showed are taken back at
  // once, also under a press.
  if (dialog.open || view.line === null || performance.now() - pressed > PRESS_MS) render();
});
