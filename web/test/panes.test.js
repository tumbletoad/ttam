// The page's panes against the terminal: for each case of cells.json PLAN's
// blocks, DETAILS of every row, TIMELINE, and EVENTS, HELPERS and COVERAGE,
// as crates/ttam/src/ui.rs writes them.
import assert from "node:assert/strict";
import { test } from "node:test";
import { agentsPane } from "../agents.js";
import { cardTitle, coverageLines, coverageTitle, eventLines, helperLines } from "../cards.js";
import { planPane } from "../plan.js";
import { STRIPS, axis, timelinePane } from "../timeline.js";
import { detailSections, detailsTitle } from "../details.js";
import { CELLS, plain, setupOf, snapshotOf } from "./oracle.js";

/** @param {any} at */
function paneOf(at) {
  const snapshot = snapshotOf(at.snapshot);
  const setup = setupOf(at);
  return { snapshot, setup, pane: agentsPane(snapshot, setup, at.now_ms) };
}

for (const at of CELLS.cases) {
  if (at.plan_blocks.length > 0) {
    test(`PLAN's blocks say what the terminal's say: ${at.name}`, () => {
      const { snapshot, setup } = paneOf(at);
      const said = planPane(snapshot, setup.providers, at.now_ms).blocks.map((block) => ({
        provider: block.provider,
        names: block.names,
        plan: block.plan,
        asking: block.asking,
        state: plain(block.state),
        lines: block.lines.map((line) => ({ mark: plain([line.mark]), label: line.label, out: line.out, figure: plain(line.figure) })),
        own: block.own,
        extras: block.extras.map(plain),
        reason: block.reason,
        details: block.details.map(([label, segs]) => [label, plain(segs)]),
      }));
      assert.deepEqual(said, at.plan_blocks);
    });
  }

  test(`DETAILS of each row says what the terminal's says: ${at.name}`, () => {
    const { snapshot, setup, pane } = paneOf(at);
    const ids = pane.rows.flatMap((row) => (row.kind === "agent" ? [row.row_id] : []));
    assert.deepEqual(
      ids,
      at.details.map((/** @type {any} */ d) => d.row_id),
    );
    for (const expected of at.details) {
      const index = snapshot.agents.findIndex((agent) => agent.row_id === expected.row_id);
      const agent = /** @type {import("../wire.js").Agent} */ (snapshot.agents[index]);
      assert.deepEqual(plain(detailsTitle(agent)), expected.title);
      assert.deepEqual(
        detailSections(pane.table, index, setup, at.now_ms).map(({ title, fields }) => ({ title, fields: fields.map((f) => [...f]) })),
        expected.sections,
        expected.row_id,
      );
    }
  });

  test(`TIMELINE says what the terminal's says: ${at.name}`, () => {
    const said = timelinePane(paneOf(at).pane.table);
    for (const form of /** @type {const} */ (["full", "short"])) {
      const cells = STRIPS[form];
      const lines = (said?.lines ?? []).map((line) =>
        line.strip === null || line.worked === undefined || line.waited === undefined
          ? [plain(line.name)]
          : [plain(line.name), plain(line.strip[form]), ...plain([line.worked, line.waited])],
      );
      const expected = at.timeline[form];
      assert.equal(axis(cells), expected.axis);
      assert.deepEqual(lines, expected.lines);
      if (said !== null) assert.deepEqual(plain(said.total), expected.total);
      if (said !== null && form === "full") assert.deepEqual(said.legend.map(plain), expected.legend);
    }
  });

  test(`EVENTS, HELPERS and COVERAGE say what the terminal's cards say: ${at.name}`, () => {
    const { snapshot, setup } = paneOf(at);
    const cards = at.cards;
    assert.deepEqual(cardTitle("EVENTS", null), cards.events_title);
    assert.deepEqual(eventLines(snapshot, setup.providers, at.now_ms), cards.events);
    assert.deepEqual(cardTitle("HELPERS", "not counted as agents"), cards.helpers_title);
    assert.deepEqual(helperLines(snapshot), cards.helpers);
    assert.deepEqual(coverageTitle(snapshot), cards.coverage_title);
    assert.deepEqual(
      coverageLines(snapshot, setup.providers, at.interval_ms).map((line) => line.segs),
      cards.coverage,
    );
  });
}
