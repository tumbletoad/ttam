// Ending a session from the page: the dialog's states as the reducer in
// end.js steps them, the answers it reads, and the words it writes, which
// are the terminal's (crates/ttam/tests/fixtures/web/cells.json) or the server's.
import assert from "node:assert/strict";
import { test } from "node:test";
import * as end from "../end.js";
import { CELLS, setupOf } from "./oracle.js";

/** @typedef {import("../end.js").State} State */
/** @typedef {import("../end.js").Step} Step */

const TICKET = "b".repeat(64);
const OWNER = { pid: 4242, started: "134000000000004242" };
/** @type {import("../end.js").Target} */
const TARGET = { rowId: "claude-a", homeId: "claude-0000000000000001", owner: OWNER, force: false };
const FACTS = [
  ["Agent", "fix the tests"],
  ["Provider", "Claude"],
  ["Project", "/home/demo/Projects/ttam"],
  ["PID", "4242, up 3m"],
  ["Also ends", "1 subagent"],
  ["Stop", "SIGTERM (graceful)"],
];
const OFFER = { ticket: TICKET, facts: FACTS, forced: false, demo: false };
const REFUSED = { refused: "subagent of fix the tests, end that instead", reason: "this subagent runs inside its parent's process" };
const OUTCOME = { ok: true, brief: "ended pid 4242 (fix the tests)", text: "Ended pid 4242 (Claude · fix the tests)." };

/** An answer of the run, as the client hands it over. @param {number} status @param {unknown} body */
const ofRun = (status, body) => ({ whose: /** @type {const} */ ("run"), current: true, status, body: typeof body === "string" ? body : JSON.stringify(body) });

/** @param {Step} step @returns {State} */
function stateOf(step) {
  return step.state;
}

/** The dialog open on OFFER for TARGET. */
function opened() {
  const pressed = end.press(end.IDLE, TARGET);
  const step = end.answered(pressed.state, TARGET, end.heardOffer(ofRun(200, OFFER)), TARGET.rowId);
  assert.equal(step.state.kind, "open");
  return step.state;
}

/**
 * The dialog `open` once it has been seen for its dwell.
 * @param {State} open
 */
function ready(open) {
  const seen = end.seen(open, open.kind === "open" ? open.offer : OFFER);
  assert.ok(seen.dwell, "a dwell starts");
  return stateOf(end.dwelt(seen.state, seen.dwell));
}

/** The dialog of `opened()` after its dwell. */
function readied() {
  return ready(opened());
}

test("a press sends the offer for the chosen row and its owner, once", () => {
  const step = end.press(end.IDLE, TARGET);
  assert.equal(step.state.kind, "offering");
  assert.deepEqual(step.send, { path: "/api/end/offer", body: { row_id: "claude-a", owner: OWNER, force: false } });
  assert.equal(step.dialog, undefined);
  const forced = end.press(end.IDLE, { ...TARGET, force: true });
  assert.equal(forced.send?.body && "force" in forced.send.body && forced.send.body.force, true);
});

test("an offer opens the dialog, and it cannot confirm before the dwell", () => {
  const pressed = end.press(end.IDLE, TARGET);
  const step = end.answered(pressed.state, TARGET, end.heardOffer(ofRun(200, OFFER)), TARGET.rowId);
  assert.equal(step.dialog, "open");
  assert.equal(step.message, undefined);
  assert.deepEqual(step.state, { kind: "open", target: TARGET, offer: OFFER, seen: "unseen" });
  const early = end.confirm(step.state);
  assert.deepEqual(early.state, step.state, "a confirm before the dwell does nothing");
  assert.equal(early.send, undefined);
  assert.equal(early.dialog, undefined);
});

test("after the dwell a confirm sends the ticket once, closes the dialog and says it is ending", () => {
  const open = opened();
  assert.equal(end.seen(open, { ...OFFER }).state, open, "the dialog of another offer was seen");
  const done = ready(open);
  assert.equal(done.kind === "open" && done.seen, "ready");
  const step = end.confirm(done);
  assert.deepEqual(step.send, { path: "/api/end/confirm", body: { ticket: TICKET } });
  assert.equal(step.dialog, "close");
  assert.equal(step.state.kind, "confirming");
  assert.deepEqual(step.message, { text: end.ending(4242), role: "subtle" });
  const again = end.confirm(step.state);
  assert.equal(again.send, undefined, "no second confirm");
  assert.equal(again.state, step.state);
});

test("Escape or Cancel closes the dialog and says the kill was cancelled", () => {
  const step = end.cancel(opened());
  assert.deepEqual(step.state, end.IDLE);
  assert.equal(step.dialog, "close");
  assert.deepEqual(step.message, { text: end.cancelled(null), role: "subtle" });
  assert.equal(end.cancel(end.IDLE).message, undefined, "nothing open, nothing said");
});

test("the dialog closes with the terminal's words when its row goes, and stays while it is there", () => {
  const open = opened();
  const home = (present) => ({ id: TARGET.homeId, label: "work", present });
  const kept = end.rows(open, ["other", "claude-a"], [home(true)]);
  assert.equal(kept.state, open);
  assert.equal(kept.dialog, undefined);
  const gone = end.rows(open, ["other"], [home(true)]);
  assert.deepEqual(gone.state, end.IDLE);
  assert.equal(gone.dialog, "close");
  assert.deepEqual(gone.message, { text: end.cancelled(end.GONE), role: "yellow" });
  const unknown = end.rows(open, ["other"], [home(null)]);
  assert.deepEqual(unknown.message, { text: end.cancelled(end.goneFrom("work")), role: "yellow" });
  const confirming = end.confirm(readied()).state;
  assert.equal(end.rows(confirming, [], []).state, confirming, "a confirm sent waits for its answer");
});

test("a busy opener sends nothing more", () => {
  const offering = end.press(end.IDLE, TARGET).state;
  for (const state of [offering, opened(), end.confirm(readied()).state]) {
    const step = end.press(state, { ...TARGET, rowId: "another" });
    assert.equal(step.state, state);
    assert.equal(step.send, undefined);
    assert.equal(step.dialog, undefined);
  }
  assert.equal(end.busy(offering), true);
  assert.equal(end.busy(end.IDLE), false);
});

test("a refused offer shows the terminal's words and opens no dialog", () => {
  const offering = end.press(end.IDLE, TARGET).state;
  const step = end.answered(offering, TARGET, end.heardOffer(ofRun(200, REFUSED)), TARGET.rowId);
  assert.deepEqual(step.state, end.IDLE);
  assert.equal(step.dialog, undefined);
  assert.deepEqual(step.message, { text: end.cannot(REFUSED.refused), role: "yellow" });
  for (const [reason, why] of Object.entries(end.REFUSALS)) {
    const refusal = end.answered(offering, TARGET, end.heardOffer(ofRun(409, reason)), TARGET.rowId);
    assert.deepEqual(refusal.message, { text: end.cannot(why), role: "yellow" }, reason);
    assert.equal(refusal.dialog, undefined);
  }
});

test("a late offer answer opens nothing: the choice moved, or the link did", () => {
  const offering = end.press(end.IDLE, TARGET).state;
  const moved = end.answered(offering, TARGET, end.heardOffer(ofRun(200, OFFER)), "another");
  assert.deepEqual(moved.state, end.IDLE);
  assert.equal(moved.dialog, undefined);
  assert.equal(moved.message, undefined);
  const elsewhere = end.answered(offering, TARGET, end.heardOffer({ ...ofRun(200, OFFER), current: false }), TARGET.rowId);
  assert.deepEqual(elsewhere.state, end.IDLE);
  assert.equal(elsewhere.dialog, undefined);
  const stale = end.answered(end.IDLE, TARGET, end.heardOffer(ofRun(200, OFFER)), TARGET.rowId);
  assert.deepEqual(stale, { state: end.IDLE });
});

test("an offer answer without the run's mark, or with a foreign one, opens nothing", () => {
  const offering = end.press(end.IDLE, TARGET).state;
  for (const whose of /** @type {const} */ (["unknown", "other"])) {
    const heard = end.heardOffer({ whose, current: true, status: 200, body: null });
    assert.deepEqual(heard, { kind: "unknown" });
    const step = end.answered(offering, TARGET, heard, TARGET.rowId);
    assert.equal(step.dialog, undefined);
    assert.deepEqual(step.message, { text: end.cannot(end.NO_ANSWER), role: "yellow" });
  }
});

test("the outcome of a confirm is the server's words, green when it ended and red when not", () => {
  const confirming = end.confirm(readied()).state;
  const ended = end.settled(confirming, end.heardOutcome(ofRun(200, OUTCOME)));
  assert.deepEqual(ended.state, end.IDLE);
  assert.deepEqual(ended.message, { text: OUTCOME.brief, role: "green" });
  const failed = end.settled(confirming, end.heardOutcome(ofRun(200, { ...OUTCOME, ok: false, brief: "could not end pid 4242: access denied" })));
  assert.deepEqual(failed.message, { text: "could not end pid 4242: access denied", role: "red" });
  const refused = end.settled(confirming, end.heardOutcome(ofRun(409, "changed")));
  assert.deepEqual(refused.message, { text: end.cancelled(end.REFUSALS["changed"] ?? ""), role: "yellow" });
  for (const step of [ended, failed, refused]) assert.equal(step.send, undefined);
  const open = end.answered(end.press(end.IDLE, TARGET).state, TARGET, end.heardOffer(ofRun(200, { ...OFFER, demo: true })), TARGET.rowId).state;
  const demo = end.confirm(ready(open)).state;
  const nothing = { ok: false, brief: CELLS.end.demo_outcome, text: CELLS.end.demo_outcome };
  assert.deepEqual(end.settled(demo, end.heardOutcome(ofRun(200, nothing))).message, { text: CELLS.end.demo_outcome, role: "subtle" });
});

test("a confirm whose answer is lost says the outcome is not known and is never sent again", () => {
  const confirming = end.confirm(readied()).state;
  for (const sent of [
    { whose: /** @type {const} */ ("unknown"), current: true, status: 0, body: null },
    { whose: /** @type {const} */ ("unknown"), current: true, status: 200, body: null },
    { whose: /** @type {const} */ ("other"), current: true, status: 200, body: null },
    { ...ofRun(200, OUTCOME), current: false },
    ofRun(200, "{not json"),
    ofRun(502, "<html>"),
  ]) {
    const heard = end.heardOutcome(sent);
    assert.deepEqual(heard, { kind: "unknown" }, JSON.stringify(sent));
    const step = end.settled(confirming, heard);
    assert.deepEqual(step.state, end.IDLE);
    assert.deepEqual(step.message, { text: end.UNKNOWN, role: "yellow" });
    assert.equal(step.send, undefined);
  }
});

test("the readers take the new answers as the page's schema has them, and nothing else", () => {
  assert.deepEqual(end.heardOffer(ofRun(200, { ...OFFER, extra: 1 })), { kind: "offer", offer: OFFER });
  assert.deepEqual(end.heardOffer(ofRun(200, REFUSED)), { kind: "refused", refused: REFUSED });
  assert.deepEqual(end.heardOffer(ofRun(409, "busy")), { kind: "refusal", reason: "busy" });
  assert.deepEqual(end.heardOffer(ofRun(200, { ...OFFER, ticket: "B".repeat(64) })), { kind: "unknown" });
  assert.deepEqual(end.heardOffer(ofRun(200, { ...OFFER, facts: [["Agent"]] })), { kind: "unknown" });
  assert.deepEqual(end.heardOffer(ofRun(409, "Not A Word")), { kind: "unknown" });
  assert.deepEqual(end.heardOutcome(ofRun(200, OUTCOME)), { kind: "outcome", outcome: OUTCOME });
  assert.deepEqual(end.heardOutcome(ofRun(200, { ok: true, brief: "x" })), { kind: "unknown" });
  assert.deepEqual(end.heardOutcome(ofRun(409, "ticket")), { kind: "refusal", reason: "ticket" });
});

test("the page writes the terminal's words around the dialog, and its dwell", () => {
  const cells = CELLS.end;
  assert.equal(end.HEADING, cells.heading);
  assert.equal(end.DEMO_NOTE, cells.demo_note);
  assert.equal(end.DWELL_MS, cells.dwell_ms);
  assert.equal(end.GONE, cells.gone);
  for (const [label, text] of cells.gone_from) assert.equal(end.goneFrom(label), text);
  assert.equal(end.NOTHING_ELSE, cells.nothing_else);
  assert.equal(end.NO_ANSWER, cells.no_answer);
  assert.equal(end.UNKNOWN, cells.unknown);
  assert.deepEqual(end.REFUSALS, cells.refusals);
  for (const [why, text] of cells.cannot) assert.equal(end.cannot(why), text);
  for (const [why, text] of cells.cancelled) assert.equal(end.cancelled(why), text);
  for (const [pid, text] of cells.ending) assert.equal(end.ending(pid), text);
});

test("the dialog shows the server's facts in its order, in the terminal's roles", () => {
  const setup = setupOf(CELLS.cases[0]);
  const shown = end.dialogText({ ...OFFER, facts: [...FACTS, ["Note", "suspended"]], demo: true }, setup);
  assert.equal(shown.heading, end.HEADING);
  assert.equal(shown.note, end.DEMO_NOTE);
  assert.equal(shown.confirm, end.LABELS.confirm);
  assert.deepEqual(
    shown.facts.map(([label]) => label),
    [...FACTS.map(([label]) => label), "Note"],
  );
  const role = (/** @type {string} */ label) => shown.facts.find(([l]) => l === label)?.[2];
  assert.equal(shown.facts.find(([l]) => l === "Project")?.[1], "~/Projects/ttam");
  assert.deepEqual(role("Agent"), ["bright"]);
  assert.deepEqual(role("Provider"), ["provider-claude"]);
  assert.deepEqual(role("Also ends"), ["yellow"]);
  assert.deepEqual(role("Note"), ["yellow"]);
  assert.deepEqual(role("Stop"), ["yellow"]);
  assert.deepEqual(role("PID"), ["text"]);
  const forced = end.dialogText({ ...OFFER, facts: [["Also ends", end.NOTHING_ELSE], ["Stop", "SIGKILL (forced)"]], forced: true }, setup);
  assert.equal(forced.note, null);
  assert.equal(forced.confirm, end.LABELS.forceConfirm);
  assert.deepEqual(forced.facts, [
    ["Also ends", end.NOTHING_ELSE, ["text"]],
    ["Stop", "SIGKILL (forced)", ["red", "bold"]],
  ]);
});

test("a link that can no longer act closes the dialog, and a confirm under way waits for its answer", () => {
  const step = end.withdrawn(opened());
  assert.deepEqual(step.state, end.IDLE);
  assert.equal(step.dialog, "close");
  assert.deepEqual(step.message, { text: end.cancelled(end.NO_ANSWER), role: "yellow" });
  assert.equal(step.send, undefined);
  for (const state of [end.IDLE, end.press(end.IDLE, TARGET).state, end.confirm(readied()).state]) {
    assert.deepEqual(end.withdrawn(state), { state });
  }
});

/** Whether `step` confirms: it sends the ticket. @param {Step} step */
const confirms = (step) => step.send?.path === "/api/end/confirm";

test("the dialog is ready once it is seen on a visible page for its dwell, which only its own timer ends", () => {
  const open = opened();
  const offer = open.kind === "open" ? open.offer : OFFER;
  assert.equal(end.ready(open), false, "not seen yet");
  assert.equal(confirms(end.confirm(open)), false, "not seen yet");
  const seen = end.seen(open, offer);
  assert.ok(seen.dwell);
  assert.equal(end.seen(seen.state, offer).dwell, undefined, "one dwell at a time");
  assert.equal(end.ready(seen.state), false, "during the dwell");
  assert.equal(confirms(end.confirm(seen.state)), false, "during the dwell");
  assert.equal(end.dwelt(seen.state, { kind: "dwell" }).state, seen.state, "another dwell's timer");
  const done = stateOf(end.dwelt(seen.state, seen.dwell));
  assert.equal(end.ready(done), true);
  const confirmed = end.confirm(done);
  assert.equal(confirms(confirmed), true);
  assert.equal(end.ready(confirmed.state), false, "a confirm under way is not ready again");
});

test("hiding the page before the dwell ends starts it again when the dialog is seen", () => {
  const open = opened();
  const offer = open.kind === "open" ? open.offer : OFFER;
  const first = end.seen(open, offer);
  const away = stateOf(end.hidden(first.state));
  assert.equal(away.kind === "open" && away.seen, "unseen");
  assert.ok(first.dwell);
  const late = stateOf(end.dwelt(away, first.dwell));
  assert.equal(end.ready(late), false, "the dwell's timer ran out while the page was hidden");
  assert.equal(confirms(end.confirm(late)), false, "the dwell's timer ran out while the page was hidden");
  const again = end.seen(late, offer);
  assert.ok(again.dwell);
  assert.notEqual(again.dwell, first.dwell);
  assert.equal(end.dwelt(again.state, first.dwell).state, again.state, "the first dwell's timer");
  const done = stateOf(end.dwelt(again.state, again.dwell));
  const back = stateOf(end.hidden(done));
  assert.equal(end.ready(back), true, "a dwell that ended stays done");
  assert.equal(confirms(end.confirm(back)), true);
});

test("a hide and a sight do nothing without an open dialog", () => {
  const confirming = end.confirm(readied()).state;
  for (const state of [end.IDLE, end.press(end.IDLE, TARGET).state, confirming]) {
    assert.equal(end.ready(state), false);
    assert.deepEqual(end.hidden(state), { state });
    assert.deepEqual(end.seen(state, OFFER), { state });
  }
});

test("a click on the confirm button counts only when it began there", () => {
  const none = new Set();
  const touch = { pointerType: "touch", pointerId: 7, detail: 1 };
  assert.equal(end.began(touch, new Set([7])), true, "the same pointer went down on the button");
  assert.equal(end.began(touch, none), false, "a tap that began on the stand-in");
  assert.equal(end.began(touch, new Set([3])), false, "another pointer went down on the button");
  assert.equal(end.began({ pointerType: "mouse", pointerId: 1, detail: 1 }, new Set([1, 7])), true, "one of two pointers on the button");
  // No pointing device: the reserved id, or no kind of pointer and no press.
  assert.equal(end.began({ pointerType: "", pointerId: -1, detail: 0 }, none), true, "the keyboard, or assistive technology");
  assert.equal(end.began({ pointerType: "", pointerId: 0, detail: 0 }, none), true, "the same, from a browser that gives another id");
  assert.equal(end.began({ pointerType: "", pointerId: 7, detail: 1 }, none), false, "a pointer of no named kind, with no press on the button");
  assert.equal(end.began({ pointerType: "", pointerId: 7, detail: 1 }, new Set([7])), true, "the same pointer after its press");
  // A plain mouse event names no pointer: a pointer's click cannot be matched to a press.
  assert.equal(end.began({ detail: 1 }, none), false, "a pointer's click with no press on the button");
  assert.equal(end.began({ detail: 1 }, new Set([1])), false, "a pointer's click, whichever pointer pressed the button");
  assert.equal(end.began({ detail: 0 }, none), true, "the keyboard there");
});

test("a pointer that pressed the confirm button and presses elsewhere counts no more", () => {
  const first = end.pressed(new Set(), 1, true);
  assert.deepEqual([...first], [1]);
  const both = end.pressed(first, 7, true);
  assert.deepEqual([...both].sort(), [1, 7]);
  // The same id again, on another element: its earlier press is no evidence for a later click.
  const elsewhere = end.pressed(both, 1, false);
  assert.deepEqual([...elsewhere], [7], "the other pointer's press stays");
  assert.equal(end.began({ pointerType: "mouse", pointerId: 1, detail: 1 }, elsewhere), false);
  assert.equal(end.began({ pointerType: "touch", pointerId: 7, detail: 1 }, elsewhere), true);
  assert.deepEqual([...both].sort(), [1, 7], "the set before is left as it was");
});
