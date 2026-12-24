// Which row of AGENTS has the keyboard's focus and which one is chosen, the
// one thing a person changes on this page. Choosing a row shows its DETAILS:
// it sends nothing and is kept nowhere but in the page's memory.

/**
 * `focus` is the row the keys move from, also while the filter leaves it out,
 * `chosen` the row DETAILS shows.
 * @typedef {{ readonly focus: string | null, readonly chosen: string | null }} Selection
 */

/** @type {Selection} */
export const NOTHING = { focus: null, chosen: null };

/** Rows that PageUp and PageDown move by. */
export const PAGE = 10;

/**
 * Where a key goes from the row at `at` of `length`, -1 for none, or null for
 * a key that goes nowhere.
 * @param {number} at @param {number} length @param {string} key
 */
export function stepped(at, length, key) {
  const steps = { ArrowDown: 1, ArrowUp: -1, PageDown: PAGE, PageUp: -PAGE, Home: -Infinity, End: Infinity };
  if (!Object.hasOwn(steps, key) || length === 0) return null;
  const step = steps[/** @type {keyof typeof steps} */ (key)];
  if (at === -1 && Number.isFinite(step)) return step > 0 ? 0 : length - 1;
  return Math.min(Math.max(at + step, 0), length - 1);
}

/**
 * The selection after a key, over the agent rows in their order, or null for
 * a key the table leaves to the browser. While a row is chosen, the choice
 * follows the focus, as the terminal's DETAILS follows its selection. Enter
 * and Space pick the focused row as a click does.
 * @param {Selection} selection
 * @param {readonly string[]} ids
 * @param {string} key
 * @returns {Selection | null}
 */
export function afterKey(selection, ids, key) {
  if (key === "Escape") return selection.chosen === null ? null : { ...selection, chosen: null };
  if (key === "Enter" || key === " ") {
    const focus = selection.focus ?? ids[0] ?? null;
    return focus === null ? null : afterPick(selection, focus);
  }
  const index = stepped(selection.focus === null ? -1 : ids.indexOf(selection.focus), ids.length, key);
  if (index === null) return null;
  const focus = /** @type {string} */ (ids[index]);
  return { focus, chosen: selection.chosen === null ? null : focus };
}

/**
 * The selection after `w`: the next row down the table that waits for you is
 * chosen, and after the last one the first. Null where none waits.
 * @param {Selection} selection
 * @param {readonly string[]} ids
 * @param {readonly string[]} waiting Those of `ids` that wait, in their order.
 */
export function nextWaiting(selection, ids, waiting) {
  const at = selection.focus === null ? -1 : ids.indexOf(selection.focus);
  const id = waiting.find((id) => ids.indexOf(id) > at) ?? waiting[0];
  return id === undefined ? null : { focus: id, chosen: id };
}

/**
 * The selection after a pointer picks a row: the row is chosen, or no longer
 * chosen when it was.
 * @param {Selection} selection
 * @param {string} id
 * @returns {Selection}
 */
export function afterPick(selection, id) {
  return { focus: id, chosen: selection.chosen === id ? null : id };
}

/**
 * The selection over a new answer's rows: one that is gone is not chosen.
 * @param {Selection} selection
 * @param {readonly string[]} ids
 * @returns {Selection}
 */
export function settle(selection, ids) {
  return selection.chosen === null || ids.includes(selection.chosen) ? selection : { ...selection, chosen: null };
}

/**
 * Where the keys that were on `row` go on, or null where there is no row: at
 * that row, or where it is gone at the next one down, or else up, that is left
 * of the rows `before`.
 * @param {string} row
 * @param {readonly string[]} before
 * @param {readonly string[]} ids
 */
export function goOn(row, before, ids) {
  const at = before.indexOf(row) + 1;
  return [row, ...before.slice(at), ...before.slice(0, at).reverse(), ...ids].find((id) => ids.includes(id)) ?? null;
}

/**
 * The row that Tab lands on: of those shown the focused one, the chosen one,
 * else the first.
 * @param {Selection} selection
 * @param {readonly string[]} ids
 */
export function tabStop(selection, ids) {
  return [selection.focus, selection.chosen, ...ids].find((id) => id !== null && ids.includes(id)) ?? null;
}
