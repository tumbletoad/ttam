// The page's entry: it starts the client on the real window and writes what
// view.js says into index.html's elements, as text only. The 1 s tick renders
// the same text again, so an element changes only when its text does: a
// screen reader then announces the status once per change. Choosing a row
// stays in this page's memory. A person can also end the chosen row's
// session: end.js decides, this file shows and sends.
import { createDom } from "./dom.js";
import * as end from "./end.js";
import { startPage } from "./page.js";
import { NOTHING, afterKey, afterPick, goOn, nextWaiting, settle, tabStop } from "./selection.js";
import { present } from "./view.js";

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

/** @param {string} id */
const button = (id) => /** @type {HTMLButtonElement} */ (element(id));
const endActions = element("end-actions");
const endOpen = button("end-open");
const endForce = button("end-force");
const endMessage = element("end-message");
const dialog = /** @type {HTMLDialogElement} */ (element("end-dialog"));
const endHeading = element("end-heading");
const endNote = element("end-note");
const endFacts = element("end-facts");
const endCancel = button("end-cancel");
const endWait = element("end-wait");
endOpen.textContent = end.LABELS.end;
endForce.textContent = end.LABELS.force;
endCancel.textContent = end.LABELS.cancel;

const still = matchMedia("(prefers-reduced-motion: reduce)");
const hour = /** @type {HTMLDetailsElement} */ (element("timeline-details"));
const pauses = /** @type {HTMLDetailsElement} */ (element("pauses-details"));
const uses = /** @type {HTMLDetailsElement} */ (element("resources-details"));
const filter = /** @type {HTMLInputElement} */ (element("filter"));
const filterFound = element("filter-found");
const filterClear = button("filter-clear");

/** @type {View | null} */
let held = null;
let selection = NOTHING;
/** @type {readonly string[]} */
let ids = [];
/** @type {readonly string[]} */
let waiting = [];
/** What RESOURCES is sorted by. @type {import("./resources.js").Order} */
let order = "cpu";
/** The PLAN blocks open to their account's details, by their keys. @type {Set<string>} */
const open = new Set();

function render() {
  const view = held;
  if (view === null) return;
  // Only the last render's time stays measured, for a check to read.
  performance.clearMeasures("render");
  const began = performance.now();
  const says = () => present(view, (ms) => -new Date(ms).getTimezoneOffset(), selection, still.matches, { timeline: hour.open, pauses: pauses.open, resources: uses.open, order, filter: filter.value });
  let text = says();
  const before = ids;
  ({ ids, waiting } = text);
  const settled = settle(selection, ids);
  if (settled !== selection) {
    selection = settled;
    text = says();
  }
  write(version, text.version);
  status.dataset["status"] = text.state;
  write(status, text.status);
  write(captured, text.captured);
  write(filterFound, text.found);
  filterClear.hidden = filter.value === "";
  if (waiting.length > 0) write(notice, "");
  const row = keysOn();
  const lost = row !== null && (row === lastRow || !ids.includes(row));
  const top = lost ? topOf(draw.row(row)) : null;
  draw.render(text, selection, open);
  endActions.hidden = !view.actions || text.details === null;
  endForce.hidden = view.setup === null || !view.setup.graceful;
  const snapshot = view.line?.snapshot;
  act(view.actions ? end.rows(ending, snapshot?.agents.map((agent) => agent.row_id) ?? [], snapshot?.homes ?? []) : end.withdrawn(ending));
  performance.measure("render", { start: began });
  if (lost) draw.row(goOn(row, before, ids) ?? "")?.focus({ preventScroll: top === null || top < 0 || top > innerHeight });
  lastRow = rowOf(document.activeElement) === null ? row : null;
}

still.addEventListener("change", () => render());
for (const pane of [hour, pauses, uses]) pane.addEventListener("toggle", () => render());

/** The row the keys were on when the table lost its last one: they go on there, or at another, once it has rows again. @type {string | null} */
let lastRow = null;
/** The row the keys are on, or go back to while nothing else has the focus. */
const keysOn = () => rowOf(document.activeElement) ?? (document.activeElement === document.body ? lastRow : null);

/** The agent row an event happened in. @param {EventTarget | null} target */
function rowOf(target) {
  const row = target instanceof Element ? target.closest("[data-row-id]") : null;
  return row instanceof HTMLElement ? row.dataset["rowId"] ?? null : null;
}

/** @param {import("./selection.js").Selection} next */
function choose(next) {
  const moved = next.focus !== selection.focus;
  selection = next;
  render();
  if (moved && next.focus !== null) draw.row(next.focus)?.focus();
}

let noticeEnds = 0;
// `w` works from anywhere on the page, as in the terminal, and says so where
// no session waits.
document.addEventListener("keydown", (event) => {
  if (event.key !== "w" || event.altKey || event.ctrlKey || event.metaKey || dialog.open || event.target === filter) return;
  const next = nextWaiting(selection, ids, waiting);
  if (next === null) {
    write(notice, `No ${filter.value.trim() === "" ? "session" : "match"} is shown waiting.`);
    clearTimeout(noticeEnds);
    noticeEnds = setTimeout(() => write(notice, ""), 5000);
    return;
  }
  choose(next);
  draw.row(next.focus)?.focus();
});

/** Gives `target` the focus again, or the page's start where it is gone or was nothing. @param {Element | null} target */
function focusAgain(target) {
  if (document.activeElement === target) return;
  if (target instanceof HTMLElement && target !== document.body) {
    target.focus({ preventScroll: true });
    if (document.activeElement === target) return;
  }
  // Tab goes on from what last had the focus, also after a blur, so the page
  // itself takes it once.
  document.body.tabIndex = -1;
  document.body.focus({ preventScroll: true });
  document.body.removeAttribute("tabindex");
}

/** How far down the window `node` stands, or null where it is not shown. @param {Element | null | undefined} node */
const topOf = (node) => (node?.checkVisibility() ? node.getBoundingClientRect().top : null);

/** @typedef {{ focus: Element | null, row: string | null, top: number | null }} Place */

/**
 * Where the keys are: on a row, or on what else has the focus, and how far
 * down the window that stands. How far down the page it is would not do: the
 * filter takes away the rows above it and brings them back.
 * @returns {Place}
 */
function here() {
  const [focus, row] = [document.activeElement, keysOn()];
  return { focus, row, top: topOf(row === null ? focus : draw.row(row)) };
}

/**
 * Goes back to `place`, which stands as far down the window as it did, or into
 * the table where there is none or its row is gone. What stood nowhere comes
 * into view for the keys, and moves nothing for a pointer.
 * @param {Place | null} place @param {boolean} byKey
 */
function goBack(place, byKey) {
  const row = place !== null && place.row === null ? null : ids.find((id) => id === place?.row) ?? tabStop(selection, ids);
  const target = row === null ? place?.focus ?? null : draw.row(row) ?? null;
  focusAgain(target);
  const top = topOf(target);
  if (top !== null && place !== null && place.top !== null) scrollBy(0, top - place.top);
  else if (byKey) target?.scrollIntoView({ block: "nearest" });
}

/**
 * A pane that shows its title until it is asked for: `key` opens it with the
 * focus on it, as in the terminal, and `key` or Escape closes it and goes back
 * to where it was opened.
 * @param {string} key @param {string} name
 */
function opensOnKey(key, name) {
  const details = /** @type {HTMLDetailsElement} */ (element(`${name}-details`));
  const pane = element(`${name}-pane`);
  /** @type {Place | null} */
  let opened = null;
  // Whoever closes it by hand stays where they are.
  details.addEventListener("toggle", () => {
    if (!details.open) opened = null;
  });
  document.addEventListener("keydown", (event) => {
    // Closing one pane can give the focus back to another, for which the
    // same key was not meant.
    if (event.defaultPrevented || event.altKey || event.ctrlKey || event.metaKey || event.repeat || dialog.open || pane.hidden || event.target === filter) return;
    // A click on its text gives the pane the focus.
    const reading = details.open && pane.contains(document.activeElement);
    if (event.key !== key && !(event.key === "Escape" && reading)) return;
    event.preventDefault();
    if (!details.open) {
      opened = here();
      details.open = true;
      render();
      element(`${name}-head`).focus({ preventScroll: true });
      pane.scrollIntoView();
      return;
    }
    // Whoever went on from it to another place stays there.
    const before = reading ? opened : null;
    details.open = false;
    if (before !== null) goBack(before, true);
  });
}
opensOnKey("?", "help");
opensOnKey("t", "timeline");
opensOnKey("W", "pauses");
opensOnKey("R", "resources");
element("resources").addEventListener("click", (event) => {
  const chosen = event.target instanceof Element ? event.target.closest("[data-order]") : null;
  if (!(chosen instanceof HTMLElement)) return;
  order = chosen.dataset["order"] === "mem" ? "mem" : "cpu";
  render();
  // The line of its button is written anew.
  /** @type {HTMLElement | null} */ (document.querySelector(`#resources [data-order="${order}"]`))?.focus();
});

/** Where `/` asked for the filter. @type {Place | null} */
let filteredFrom = null;
/** Clears the filter. Whoever was typing in it goes back to where they were, and anyone else stays there. @param {boolean} byKey */
function clearFilter(byKey) {
  const typing = document.activeElement === filter || document.activeElement === filterClear;
  const place = typing ? filteredFrom : here();
  filteredFrom = null;
  filter.value = "";
  render();
  goBack(place, byKey);
}
filter.addEventListener("input", () => render());
// What it finds stands below it, where a phone's keyboard can be. A browser
// brings no more than the field itself into view, without its outline.
filter.addEventListener("focus", () => {
  const { top } = filter.getBoundingClientRect();
  if (top < 4 || top > innerHeight / 2) pane.scrollIntoView();
});
// A click that no pointer made came from a key.
filterClear.addEventListener("click", (event) => clearFilter(event.detail === 0));
filter.addEventListener("keydown", (event) => {
  if (event.key !== "Enter" && event.key !== "ArrowDown") return;
  const first = tabStop(selection, ids);
  if (first === null || event.isComposing) return;
  event.preventDefault();
  draw.row(first)?.focus();
});
// As in the terminal, Escape clears the filter before it hides DETAILS.
document.addEventListener("keydown", (event) => {
  if (event.defaultPrevented || event.altKey || event.ctrlKey || event.metaKey || event.isComposing || dialog.open || pane.hidden) return;
  if (event.key === "/" && event.target !== filter) {
    event.preventDefault();
    if (document.activeElement !== filterClear) filteredFrom = here();
    filter.select();
  } else if (event.key === "Escape" && (filter.value !== "" || event.target === filter)) {
    event.preventDefault();
    clearFilter(true);
  }
});
agents.addEventListener("keydown", (event) => {
  if (event.altKey || event.ctrlKey || event.metaKey || (event.key === "Escape" && filter.value !== "")) return;
  const from = rowOf(event.target);
  const next = afterKey(from === null ? selection : { ...selection, focus: from }, ids, event.key);
  if (next === null) return;
  event.preventDefault();
  choose(next);
});
agents.addEventListener("click", (event) => {
  const id = rowOf(event.target);
  if (id === null) return;
  // A choice made with a pointer brings DETAILS into view when it is below.
  choose(afterPick(selection, id));
  const details = element("details-pane");
  if (!details.hidden && details.getBoundingClientRect().top > innerHeight) details.scrollIntoView({ block: "nearest" });
});
// A block opens and closes by a click or tap anywhere outside its details,
// whose text stays free to select, and by its head's button from the
// keyboard. A drag that selected a block's text is no click; the head is a
// button, and a click on a button leaves a selection elsewhere as it is.
element("plan").addEventListener("click", (event) => {
  const target = event.target instanceof Element ? event.target : null;
  const block = target?.closest("[data-block]");
  if (!(block instanceof HTMLElement) || target?.closest(".b-details")) return;
  if (!target?.closest(".b-head") && event.detail > 0 && getSelection()?.isCollapsed === false) return;
  const key = block.dataset["block"] ?? "";
  if (!open.delete(key)) open.add(key);
  render();
});
agents.addEventListener("focusin", (event) => {
  const id = rowOf(event.target);
  if (id !== null && id !== selection.focus) {
    selection = { ...selection, focus: id };
    render();
  }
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

const page = startPage(window, (view) => {
  held = view;
  render();
});
