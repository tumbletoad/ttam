// Choosing a row: the keys and the pointer move the focus and the choice
// over the agent rows, and an answer without a row lets it go.
import assert from "node:assert/strict";
import { test } from "node:test";
import { NOTHING, PAGE, afterKey, afterPick, goOn, nextCalling, settle, stepped, tabStop } from "../selection.js";

const IDS = Array.from({ length: 14 }, (_, n) => `row-${n + 1}`);

/** @param {import("../selection.js").Selection} from @param {...string} keys */
function press(from, ...keys) {
  let selection = from;
  for (const key of keys) selection = afterKey(selection, IDS, key) ?? selection;
  return selection;
}

test("Tab lands on the first row, Down three times and Enter choose the fourth, Escape lets it go and the focus stays", () => {
  assert.equal(tabStop(NOTHING, IDS), "row-1");
  const tabbed = { focus: tabStop(NOTHING, IDS), chosen: null };
  const chosen = press(tabbed, "ArrowDown", "ArrowDown", "ArrowDown", "Enter");
  assert.deepEqual(chosen, { focus: "row-4", chosen: "row-4" });
  assert.deepEqual(press(chosen, "Escape"), { focus: "row-4", chosen: null });
  assert.equal(tabStop(press(chosen, "Escape"), IDS), "row-4");
});

test("while a row is chosen the choice follows the focus, as DETAILS follows the terminal's selection", () => {
  const chosen = { focus: "row-2", chosen: "row-2" };
  assert.deepEqual(press(chosen, "ArrowDown"), { focus: "row-3", chosen: "row-3" });
  assert.deepEqual(press({ focus: "row-2", chosen: null }, "ArrowDown"), { focus: "row-3", chosen: null });
});

test("the keys stop at the ends, page by ten rows, and leave every other key to the browser", () => {
  assert.deepEqual(press({ focus: "row-1", chosen: null }, "ArrowUp"), { focus: "row-1", chosen: null });
  assert.deepEqual(press({ focus: "row-14", chosen: null }, "ArrowDown"), { focus: "row-14", chosen: null });
  assert.deepEqual(press({ focus: "row-1", chosen: null }, "PageDown"), { focus: `row-${1 + PAGE}`, chosen: null });
  assert.deepEqual(press({ focus: "row-3", chosen: null }, "PageUp"), { focus: "row-1", chosen: null });
  assert.deepEqual(press({ focus: "row-3", chosen: null }, "End"), { focus: "row-14", chosen: null });
  assert.deepEqual(press({ focus: "row-9", chosen: null }, "Home"), { focus: "row-1", chosen: null });
  assert.deepEqual(press(NOTHING, " "), { focus: "row-1", chosen: "row-1" });
  for (const key of ["Tab", "a", "x", "ArrowLeft", "F5"]) assert.equal(afterKey({ focus: "row-1", chosen: null }, IDS, key), null, key);
  assert.equal(afterKey({ focus: "row-1", chosen: null }, IDS, "Escape"), null, "Escape with nothing chosen is the browser's");
  assert.equal(afterKey(NOTHING, [], "ArrowDown"), null);
});

test("from no row the keys down start at the first and those up at the last, and Home and End go to theirs", () => {
  const from = (/** @type {string} */ key) => stepped(-1, 14, key);
  assert.deepEqual(["Home", "ArrowDown", "PageDown", "End", "ArrowUp", "PageUp"].map(from), [0, 0, 0, 13, 13, 13]);
});

test("w chooses the next row that calls, round the table", () => {
  const calling = ["row-3", "row-9"];
  const at = (/** @type {string | null} */ focus) => nextCalling({ focus, chosen: null }, IDS, calling)?.chosen;
  assert.deepEqual([null, "row-1", "row-3", "row-5", "row-9", "row-14"].map(at), ["row-3", "row-3", "row-9", "row-9", "row-3", "row-3"]);
  assert.deepEqual(nextCalling(NOTHING, IDS, ["row-3"]), { focus: "row-3", chosen: "row-3" });
  assert.equal(nextCalling({ focus: "row-1", chosen: "row-1" }, IDS, []), null);
});

test("w follows consecutive calls and starts over when the filter hides the focus", () => {
  const ids = ["first", "wait", "also", "last"];
  const calls = ["wait", "also"];
  const first = nextCalling({ focus: "hidden", chosen: null }, ids, calls);
  assert.deepEqual(first, { focus: "wait", chosen: "wait" });
  const second = nextCalling(first, ids, calls);
  assert.deepEqual(second, { focus: "also", chosen: "also" });
  assert.deepEqual(nextCalling(second, ids, calls), first);
});

test("a pointer chooses a row, and picking it again lets it go", () => {
  const picked = afterPick(NOTHING, "row-5");
  assert.deepEqual(picked, { focus: "row-5", chosen: "row-5" });
  assert.deepEqual(afterPick(picked, "row-5"), { focus: "row-5", chosen: null });
  assert.deepEqual(afterPick(picked, "row-6"), { focus: "row-6", chosen: "row-6" });
});

test("a chosen row stays chosen across answers while it is shown, and the keys find it again", () => {
  const chosen = { focus: "row-4", chosen: "row-4" };
  assert.equal(settle(chosen, IDS), chosen, "the same selection, so nothing renders again");
  const others = IDS.filter((id) => id !== "row-4");
  const without = settle(chosen, others);
  assert.deepEqual(without, { focus: "row-4", chosen: null });
  assert.deepEqual([tabStop(without, others), tabStop(without, []), tabStop(without, IDS)], ["row-1", null, "row-4"]);
  assert.equal(tabStop({ focus: "row-4", chosen: "row-6" }, others), "row-6");
  assert.deepEqual(press({ focus: "gone", chosen: null }, "ArrowDown"), { focus: "row-1", chosen: null });
});

test("the keys go on at the next row down when theirs is gone, else at the next one up", () => {
  const without = (/** @type {string[]} */ ...gone) => IDS.filter((id) => !gone.includes(id));
  assert.equal(goOn("row-4", IDS, IDS), "row-4");
  assert.equal(goOn("row-4", IDS, without("row-4")), "row-5");
  assert.equal(goOn("row-4", IDS, without("row-4", "row-5", "row-6")), "row-7");
  assert.equal(goOn("row-14", IDS, without("row-14", "row-13")), "row-12");
  assert.equal(goOn("row-4", IDS, []), null);
  assert.equal(goOn("row-4", [], IDS), "row-4", "a row that is back");
  assert.equal(goOn("row-4", [], without("row-4")), "row-1");
});

test("when a refresh moves the surviving rows, focus follows their previous order", () => {
  const before = ["a", "b", "c", "d", "e", "f"];
  assert.equal(goOn("c", before, ["new", "b", "f", "e"]), "e");
  assert.equal(goOn("c", before, ["new", "b", "a"]), "b");
  assert.equal(goOn("c", before, ["new", "another"]), "new");
});

test("Enter or Space on the chosen row lets it go, as a second click does, and on another row chooses that one", () => {
  for (const key of ["Enter", " "]) {
    const chosen = press({ focus: "row-4", chosen: null }, key);
    assert.deepEqual(chosen, { focus: "row-4", chosen: "row-4" }, key);
    assert.deepEqual(press(chosen, key), { focus: "row-4", chosen: null }, key);
    assert.deepEqual(press({ focus: "row-5", chosen: "row-4" }, key), { focus: "row-5", chosen: "row-5" }, key);
  }
});
