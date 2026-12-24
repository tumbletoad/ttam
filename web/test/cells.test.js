// The page against the terminal: crates/ttam/tests/fixtures/web/cells.json holds what
// the terminal view writes in the top bar and in every cell of the agents table for
// the demo and invented variants, where nothing is cut, and in the short
// forms of CONTEXT and LAST. The page must write the same text in the same
// roles for the same snapshots, clock and setup.
import assert from "node:assert/strict";
import { test } from "node:test";
import { agentsPane } from "../agents.js";
import { topBar } from "../bar.js";
import { creditBalance, groupUsages } from "../plan.js";
import { ONE_CLUSTER_EACH, age, bytes, cpuText, outTokens, percent, shortPath, takeWidth, tokens, truncate, width } from "../cells.js";
import { CELLS, plain, setupOf, snapshotOf } from "./oracle.js";

/** A pane's rows in the fixture's shape. @param {ReturnType<typeof agentsPane>} pane */
function rowsOf(pane) {
  return pane.rows.map((row) => {
    if (row.kind === "agent") {
      const cells = Object.fromEntries(Object.entries(row.cells).map(([id, cell]) => [id, { align: cell.align, segs: plain(cell.segs) }]));
      return { kind: row.kind, row_id: row.row_id, cells, ...(row.found ? {} : { parent_only: true }) };
    }
    const { key, usage, ...parts } = row;
    const said = Object.fromEntries(Object.entries(parts).map(([name, value]) => [name, Array.isArray(value) ? plain(value) : value]));
    return usage === undefined ? said : { ...said, usage: usageOf(usage) };
  });
}

for (const at of CELLS.cases) {
  test(`the page writes the terminal's cells: ${at.name}`, () => {
    const snapshot = snapshotOf(at.snapshot);
    const setup = setupOf(at);
    const pane = agentsPane(snapshot, setup, at.now_ms, false, groupUsages(snapshot, setup.providers, at.now_ms), at.filter);
    // The terminal shortens a header to its column's width; the page keeps it whole.
    const columns = (/** @type {readonly { id: string, align: string }[]} */ list) => list.map(({ id, align }) => ({ id, align }));
    assert.deepEqual(columns(pane.columns), columns(at.columns));
    const expected = new Map(at.rows.map((/** @type {any} */ row, /** @type {number} */ index) => [index, row]));
    rowsOf(pane).forEach((row, index) => assert.deepEqual(row, expected.get(index), `row ${index}`));
    assert.equal(pane.rows.length, at.rows.length);
    // The page draws a row per key: two homes under one label are two groups.
    assert.equal(new Set(pane.rows.map((row) => row.key)).size, pane.rows.length);
    assert.equal(pane.empty, at.rows.length > 0 || at.empty !== null ? at.empty : `No sessions match "${at.filter}".`);
    assert.equal(pane.found, at.found);
    const bar = topBar(pane.table, setup, at.now_ms, () => at.utc_offset_s / 60, at.waiting);
    // The fixture leaves out the blank runs between the bar's items, which
    // the page draws as gaps.
    const shown = (/** @type {typeof bar.left} */ items) => plain(items.flatMap((item) => item.segs).filter((seg) => seg.length > 1 || seg[0].trim() !== ""));
    assert.deepEqual({ left: shown(bar.left), right: shown(bar.right) }, at.bar);
  });
}

test("a filter finds the rows that the terminal's finds", () => {
  const at = CELLS.cases[0];
  for (const [filter, ids] of CELLS.filters) {
    const { rows } = agentsPane(snapshotOf(at.snapshot), setupOf(at), at.now_ms, false, undefined, filter);
    assert.deepEqual(rows.flatMap((row) => (row.kind === "agent" && row.found ? [row.row_id] : [])), ids, filter);
  }
});

test("a second host with a wide CPU rate lines up with other rows only while shown", () => {
  const snapshot = structuredClone(snapshotOf("wide"));
  const resource = snapshot.resources.find((r) => r.owner.pid === 7900);
  assert.ok(resource);
  resource.cpu_percent = 12500;
  const unknown = snapshot.resources.find((r) => r.owner.pid === 3812);
  assert.ok(unknown);
  unknown.cpu_percent = null;
  const at = CELLS.cases[0];
  const setup = setupOf(at);
  const readings = (filter = "") => {
    const { rows } = agentsPane(snapshot, setup, at.now_ms, false, undefined, filter);
    return rows.map((row) => {
      const cpu = row.kind === "agent" ? row.cells.cpu?.segs : row.cpu;
      return cpu?.map(([text]) => text).join("") ?? "";
    });
  };
  const all = readings();
  assert.ok(all.some((cell) => cell.endsWith(" 12500")));
  assert.ok(all.some((cell) => /\S     —$/u.test(cell)));
  assert.ok(all.some((cell) => cell.endsWith("  23.4")));
  assert.ok(readings("ttam-ui").some((cell) => /\S 23\.4$/u.test(cell)));
});

test("the page shortens a path by the home as the terminal does", () => {
  for (const { path, home, text } of CELLS.paths) assert.equal(shortPath(path, home), text, path);
});

/** A group line's usage in the fixture's shape. @param {import("../plan.js").GroupUsage} usage */
function usageOf(usage) {
  const [share, reset] = plain([usage.share, usage.reset]);
  return { ...usage, share, reset, state: plain(usage.state), note: plain(usage.note) };
}

for (const at of CELLS.cases) {
  if (at.group_usages.length === 0) continue;
  test(`every home's group line says of its account what the terminal's says: ${at.name}`, () => {
    const snapshot = snapshotOf(at.snapshot);
    const said = [...groupUsages(snapshot, setupOf(at).providers, at.now_ms)].map(([home, usage]) => [home, usageOf(usage)]);
    assert.deepEqual(said, at.group_usages);
  });
}

/** The short form of a row's CONTEXT and LAST, in the fixture's shape. @param {ReturnType<typeof agentsPane>["rows"][number]} row */
function compactOf(row) {
  if (row.kind !== "agent") return [];
  /** @type {Record<string, { align: string, segs: unknown }>} */
  const cells = {};
  for (const id of /** @type {const} */ (["context", "last"])) {
    const cell = row.cells[id];
    if (cell !== undefined) cells[id] = { align: cell.align, segs: plain(cell.short ?? cell.segs) };
  }
  return [[row.row_id, cells]];
}

for (const at of CELLS.cases) {
  test(`the short forms of CONTEXT and LAST say what the terminal's narrowest say: ${at.name}`, () => {
    const pane = agentsPane(snapshotOf(at.snapshot), setupOf(at), at.now_ms, false, undefined, at.filter);
    assert.deepEqual(pane.rows.flatMap(compactOf), at.compact);
  });
}

test("the page formats every number as the terminal does, at each rounding edge", () => {
  /** @type {[string, (value: number) => string][]} */
  const formatters = [
    ["tokens", tokens],
    ["out_tokens", outTokens],
    ["bytes", bytes],
    ["percent", percent],
    ["cpu", cpuText],
    ["age", age],
  ];
  for (const [name, format] of formatters) {
    for (const [value, text] of CELLS.formats[name]) assert.equal(format(value), text, `${name}(${value})`);
  }
  for (const [value, text] of CELLS.formats.credits) assert.equal(creditBalance(value), text, `credits(${JSON.stringify(value)})`);
});

test("each code point the page measures without a segmenter is a grapheme cluster of its own", () => {
  const points = [];
  for (let cp = 0; cp <= 0x10ffff; cp += 1) {
    const c = String.fromCodePoint(cp);
    if (ONE_CLUSTER_EACH.test(c)) points.push(c);
  }
  // Each one between each other one, and after itself.
  const text = points.flatMap((c) => [c, c]).join("");
  const segments = Array.from(new Intl.Segmenter(undefined, { granularity: "grapheme" }).segment(text), (part) => part.segment);
  assert.deepEqual(segments, Array.from(text));
});

test("the page measures and cuts text where the terminal does", () => {
  for (const { text, width: cells, cuts } of CELLS.widths) {
    assert.equal(width(text), cells, JSON.stringify(text));
    cuts.forEach((/** @type {string} */ cut, /** @type {number} */ at) => assert.equal(truncate(text, at), cut, `${JSON.stringify(text)} in ${at}`));
  }
});

test("PROJECT compares branch starts and folder ends in whole cells", () => {
  assert.deepEqual(takeWidth("feature/menu", 9), { text: "feature/m", used: 9 });
  assert.deepEqual(takeWidth("/demo/new name~", 9, true), { text: "new name~", used: 9 });
  assert.deepEqual(takeWidth("main", 9, true), { text: "main", used: 4 });
  assert.deepEqual(takeWidth("fe\u0301ature/menu", 9), { text: "fe\u0301ature/m", used: 9 });
  assert.deepEqual(takeWidth("📂/service", 9, true), { text: "/service", used: 8 });
});

test("a folder end takes only the whole cells available", () => {
  assert.deepEqual(takeWidth("checkout", 3.5, true), { text: "out", used: 3 });
  assert.deepEqual(takeWidth("checkout", 0, true), { text: "", used: 0 });
  assert.deepEqual(takeWidth("checkout", -1), { text: "", used: 0 });
});

test("the page's columns are the terminal's, in its order", () => {
  const pane = agentsPane(snapshotOf("json/snapshot-demo.json"), setupOf(CELLS.cases[0]), CELLS.cases[0].now_ms);
  assert.deepEqual(
    pane.columns.map((column) => column.id),
    CELLS.column_order,
  );
});
