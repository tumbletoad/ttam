// Ending a session from the page, as x does in the live view. A press sends
// an offer; the server answers with the terminal's facts and a ticket, or
// with its refusal; the dialog can confirm only once it has been seen for the
// terminal's dwell; a confirm sends the ticket once and its answer is the
// outcome. Every word
// around the dialog is the terminal's
// (crates/ttam/tests/fixtures/web/cells.json), and facts, refusals and outcomes are the
// server's. An answer that does not carry the mark of the link it was sent
// with says nothing of the run: no dialog opens on it, and it is no outcome.
// This module only decides; app.js shows and sends.
import { shortPath } from "./cells.js";
import { readEndOffer, readEndOutcome, readRefusal } from "./reader.js";

/** @typedef {import("./wire.js").EndOffer} EndOffer */
/** @typedef {import("./wire.js").EndRefused} EndRefused */
/** @typedef {import("./wire.js").EndOutcome} EndOutcome */
/** @typedef {import("./wire.js").EndAsk} EndAsk */
/** @typedef {import("./wire.js").EndConfirm} EndConfirm */
/** @typedef {import("./wire.js").ProcessKey} ProcessKey */
/** @typedef {import("./wire.js").Setup} Setup */

export const HEADING = "End this agent's process?";
export const DEMO_NOTE = "Demo data: confirming does nothing.";
/** How long the dialog must have been shown before it can confirm. */
export const DWELL_MS = 300;
/** Why the dialog closes when its row goes. */
export const GONE = "the row is no longer observed";
/** Why it closes when its row goes while its home could not be looked at. @param {string} label */
export const goneFrom = (label) => `${GONE}: home ${JSON.stringify(label)} could not be looked at`;
/** What "Also ends" says when nothing else ends. */
export const NOTHING_ELSE = "nothing else";
/** Why the server refused an end request, by its reason. @type {Readonly<Record<string, string>>} */
export const REFUSALS = {
  busy: "another kill is still running",
  changed: "the row has changed since it was shown",
  shutting_down: "ttam web is stopping",
  starting: "ttam web has no fresh snapshot yet",
  ticket: "the confirmation is no longer valid",
};
export const NO_ANSWER = "no answer from this run";
export const UNKNOWN = "No answer from this run: the outcome is not known.";

/** @param {string} brief */
export const cannot = (brief) => `cannot kill: ${brief}`;
/** @param {string | null} why */
export const cancelled = (why) => (why === null ? "kill cancelled" : `kill cancelled: ${why}`);
/** @param {number} pid */
export const ending = (pid) => `ending pid ${pid}…`;

/** The page's own controls. */
export const LABELS = {
  end: "End session…",
  check: "Check if TTAM can end it…",
  force: "Force end…",
  cancel: "Cancel",
  confirm: "End process",
  forceConfirm: "Force end",
};

/**
 * The row a press named, its owner as the snapshot names it, and whether to
 * force the stop.
 * @typedef {{ rowId: string, homeId: string, owner: ProcessKey, force: boolean }} Target
 */

/**
 * One run of the dwell, which only the timer started for it ends.
 * @typedef {{ readonly kind: "dwell" }} Dwell
 */

/**
 * How long the open dialog has been seen: not yet on a visible page, or
 * hidden before its dwell ended ("unseen"); for a dwell under way; or for
 * the whole dwell ("ready").
 * @typedef {"unseen" | Dwell | "ready"} Seen
 */

/**
 * @typedef {{ kind: "idle" }
 *   | { kind: "offering", target: Target }
 *   | { kind: "open", target: Target, offer: EndOffer, seen: Seen }
 *   | { kind: "confirming", target: Target, demo: boolean }} State
 */

/** @typedef {{ text: string, role: "subtle" | "yellow" | "green" | "red" }} Message */

/** @typedef {{ path: "/api/end/offer", body: EndAsk } | { path: "/api/end/confirm", body: EndConfirm }} Send */

/**
 * The next state, and what to say, send and do with the dialog; `dwell` is
 * a dwell to time, whose end is told with `dwelt`.
 * @typedef {{ state: State, message?: Message, send?: Send, dialog?: "open" | "close", dwell?: Dwell }} Step
 */

/**
 * An answer as the client hands it over: whose it is by its mark, whether
 * the tab still has the link it was sent with, and its body when it is the
 * run's. Status 0 is no answer.
 * @typedef {{ whose: "run" | "other" | "unknown", current: boolean, status: number, body: string | null }} Sent
 */

/**
 * What an answer says: an offer, the terminal's refusal of the row, the
 * outcome, the server's refusal of the request, or nothing the page can
 * take as the run's.
 * @typedef {{ kind: "offer", offer: EndOffer }
 *   | { kind: "refused", refused: EndRefused }
 *   | { kind: "outcome", outcome: EndOutcome }
 *   | { kind: "refusal", reason: string }
 *   | { kind: "unknown" }} Heard
 */

/** @type {State} */
export const IDLE = { kind: "idle" };
/** @type {Heard} */
const UNHEARD = { kind: "unknown" };

/**
 * The body of the run's answer, its status and whether it was refused.
 * @param {Sent} sent
 * @returns {{ status: number, body: string } | null}
 */
function theRuns(sent) {
  return sent.whose === "run" && sent.current && sent.body !== null ? { status: sent.status, body: sent.body } : null;
}

/** A refused request's reason. @param {string} body @returns {Heard} */
function refusal(body) {
  const reason = readRefusal(body);
  return reason.ok ? { kind: "refusal", reason: reason.value } : UNHEARD;
}

/** @param {Sent} sent @returns {Heard} */
export function heardOffer(sent) {
  const answer = theRuns(sent);
  if (answer === null) return UNHEARD;
  if (answer.status !== 200) return refusal(answer.body);
  const read = readEndOffer(answer.body);
  if (!read.ok) return UNHEARD;
  return "ticket" in read.value ? { kind: "offer", offer: read.value } : { kind: "refused", refused: read.value };
}

/** @param {Sent} sent @returns {Heard} */
export function heardOutcome(sent) {
  const answer = theRuns(sent);
  if (answer === null) return UNHEARD;
  if (answer.status !== 200) return refusal(answer.body);
  const read = readEndOutcome(answer.body);
  return read.ok ? { kind: "outcome", outcome: read.value } : UNHEARD;
}

/** @param {string} reason */
const why = (reason) => REFUSALS[reason] ?? reason;

/** Whether a press now would send nothing. @param {State} state */
export const busy = (state) => state.kind !== "idle";

/**
 * Check the chosen row again even if its last reading had no End action.
 * @param {State} state @param {Target} target @returns {Step}
 */
export function press(state, target) {
  if (busy(state)) return { state };
  return {
    state: { kind: "offering", target },
    send: { path: "/api/end/offer", body: { row_id: target.rowId, owner: target.owner, force: target.force } },
  };
}

/**
 * The answer to the offer for `target`, with the row chosen when it came.
 * @param {State} state @param {Target} target @param {Heard} heard @param {string | null} chosen
 * @returns {Step}
 */
export function answered(state, target, heard, chosen) {
  if (state.kind !== "offering" || state.target !== target) return { state };
  // The person has moved on: what they pressed for is not what is chosen.
  if (chosen !== target.rowId) return { state: IDLE };
  switch (heard.kind) {
    case "offer":
      return { state: { kind: "open", target, offer: heard.offer, seen: "unseen" }, dialog: "open" };
    case "refused":
      return { state: IDLE, message: { text: cannot(heard.refused.refused), role: "yellow" } };
    case "refusal":
      return { state: IDLE, message: { text: cannot(why(heard.reason)), role: "yellow" } };
    default:
      return { state: IDLE, message: { text: cannot(NO_ANSWER), role: "yellow" } };
  }
}

/**
 * The dialog of `offer` has been painted on a visible page: its dwell
 * starts, unless one is under way or done.
 * @param {State} state @param {EndOffer} offer @returns {Step}
 */
export function seen(state, offer) {
  if (state.kind !== "open" || state.offer !== offer || state.seen !== "unseen") return { state };
  /** @type {Dwell} */
  const dwell = { kind: "dwell" };
  return { state: { ...state, seen: dwell }, dwell };
}

/**
 * The page is hidden: a dwell under way is lost, and starts again once the
 * dialog is seen. A dwell that ended stays done.
 * @param {State} state @returns {Step}
 */
export function hidden(state) {
  if (state.kind !== "open" || typeof state.seen !== "object") return { state };
  return { state: { ...state, seen: "unseen" } };
}

/**
 * The timer of `dwell` ran out: if it is the dialog's dwell under way, the
 * dialog has been seen for the whole of it.
 * @param {State} state @param {Dwell} dwell @returns {Step}
 */
export function dwelt(state, dwell) {
  return state.kind === "open" && state.seen === dwell ? { state: { ...state, seen: "ready" } } : { state };
}

/** Cancel or Escape. @param {State} state @returns {Step} */
export function cancel(state) {
  if (state.kind !== "open") return { state };
  return { state: IDLE, dialog: "close", message: { text: cancelled(null), role: "subtle" } };
}

/** Whether the dialog can confirm: it has been seen for the whole dwell. @param {State} state */
export const ready = (state) => state.kind === "open" && state.seen === "ready";

/**
 * The pointers whose last press went down on the confirm button, after one
 * more press. A pointer that pressed the button and then presses elsewhere
 * no longer counts: its id can come again, and its earlier press says
 * nothing of a later click.
 * @param {ReadonlySet<number>} down
 * @param {number} pointerId The pointer that went down.
 * @param {boolean} onButton Whether it went down on the confirm button.
 * @returns {Set<number>}
 */
export function pressed(down, pointerId, onButton) {
  const next = new Set(down);
  if (onButton) next.add(pointerId);
  else next.delete(pointerId);
  return next;
}

/**
 * Whether a click on the confirm button began on it. A pointer's click counts
 * only when that very pointer went down on the button. A click no pointing
 * device made counts: it carries the id reserved for that, or names no kind
 * of pointer and no press. Where a browser's click is a plain mouse event, it
 * names no pointer and cannot be matched to a press, so only a click with no
 * press, the keyboard's or assistive technology's, counts there.
 * @param {{ readonly pointerType?: string, readonly pointerId?: number, readonly detail: number }} click
 * @param {ReadonlySet<number>} down The pointers that went down on the button and were not cancelled.
 */
export function began(click, down) {
  if (click.pointerId === undefined) return click.detail === 0;
  if (click.pointerId === -1 || (click.pointerType === "" && click.detail === 0)) return true;
  return down.has(click.pointerId);
}

/**
 * The confirm button was activated. Before the dialog is ready it does
 * nothing.
 * @param {State} state @returns {Step}
 */
export function confirm(state) {
  if (state.kind !== "open" || state.seen !== "ready") return { state };
  return {
    state: { kind: "confirming", target: state.target, demo: state.offer.demo },
    send: { path: "/api/end/confirm", body: { ticket: state.offer.ticket } },
    dialog: "close",
    message: { text: ending(state.target.owner.pid), role: "subtle" },
  };
}

/**
 * The answer to the confirm. A lost one says the outcome is not known: the
 * page never sends it again.
 * @param {State} state @param {Heard} heard @returns {Step}
 */
export function settled(state, heard) {
  if (state.kind !== "confirming") return { state };
  switch (heard.kind) {
    case "outcome": {
      // As the terminal says it: the demo's outcome is no failure.
      const { ok, brief } = heard.outcome;
      return { state: IDLE, message: { text: brief, role: state.demo ? "subtle" : ok ? "green" : "red" } };
    }
    case "refusal":
      return { state: IDLE, message: { text: cancelled(why(heard.reason)), role: "yellow" } };
    default:
      return { state: IDLE, message: { text: UNKNOWN, role: "yellow" } };
  }
}

/**
 * The rows and homes the newest snapshot shows: an open dialog whose row is
 * gone closes, and names the row's home when it could not be looked at.
 * @param {State} state @param {readonly string[]} ids
 * @param {readonly { id: string, label: string, present: boolean | null }[]} homes
 * @returns {Step}
 */
export function rows(state, ids, homes) {
  if (state.kind !== "open" || ids.includes(state.target.rowId)) return { state };
  const home = homes.find((home) => home.id === state.target.homeId && home.present === null);
  const why = home === undefined ? GONE : goneFrom(home.label);
  return { state: IDLE, dialog: "close", message: { text: cancelled(why), role: "yellow" } };
}

/**
 * The tab's link can no longer act, as when it ended: an open dialog closes.
 * @param {State} state @returns {Step}
 */
export function withdrawn(state) {
  if (state.kind !== "open") return { state };
  return { state: IDLE, dialog: "close", message: { text: cancelled(NO_ANSWER), role: "yellow" } };
}

/**
 * A fact's label, its value and the value's role and flags.
 * @typedef {[string, string, string[]]} Fact
 */

/**
 * What the dialog of `offer` says: the facts in the server's order, in the
 * terminal's roles, with the project shortened as DETAILS does.
 * @param {EndOffer} offer @param {Pick<Setup, "home" | "providers">} setup
 * @returns {{ heading: string, note: string | null, facts: Fact[], confirm: string }}
 */
export function dialogText(offer, setup) {
  const facts = offer.facts.map(([label, value]) => {
    /** @type {Fact} */
    const fact = [label, value, ["text"]];
    switch (label) {
      case "Agent":
        fact[2] = ["bright"];
        break;
      case "Provider": {
        const provider = setup.providers.find((p) => p.label === value);
        fact[2] = [provider === undefined ? "text" : `provider-${provider.id}`];
        break;
      }
      case "Project":
        fact[1] = shortPath(value, setup.home);
        fact[2] = ["soft"];
        break;
      case "Also ends":
        if (value !== NOTHING_ELSE) fact[2] = ["yellow"];
        break;
      case "Note":
        fact[2] = ["yellow"];
        break;
      case "Stop":
        fact[2] = offer.forced ? ["red", "bold"] : ["yellow"];
        break;
    }
    return fact;
  });
  return { heading: HEADING, note: offer.demo ? DEMO_NOTE : null, facts, confirm: offer.forced ? LABELS.forceConfirm : LABELS.confirm };
}
