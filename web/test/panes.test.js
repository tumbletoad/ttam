// The page's panes against the terminal: for each case of cells.json PLAN's
// blocks, DETAILS of every row, TIMELINE, PAUSES, PROJECTS, RESOURCES, and EVENTS,
// HELPERS and COVERAGE, as the terminal view writes them.
import assert from "node:assert/strict";
import { test } from "node:test";
import { agentsPane, keyOf } from "../agents.js";
import { cardTitle, coverageLines, coverageTitle, eventLines, helperLines } from "../cards.js";
import { COLUMNS, pausesPane } from "../pauses.js";
import { planPane } from "../plan.js";
import { folderKey, projectsPane } from "../projects.js";
import { resourcesPane } from "../resources.js";
import { STRIPS, axis, timelinePane, together, totalsOf } from "../timeline.js";
import { detailSections, detailsTitle } from "../details.js";
import { CELLS, plain, setupOf, snapshotOf } from "./oracle.js";

/** @param {any} at */
function paneOf(at) {
  const snapshot = snapshotOf(at.snapshot);
  const setup = setupOf(at);
  return { snapshot, setup, pane: agentsPane(snapshot, setup, at.now_ms, false, undefined, at.filter) };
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
    const work = at.timeline.full.working;
    assert.deepEqual(said?.work ?? null, work ?? null);
    if (work) {
      assert.deepEqual(said?.legend.slice(0, 3).map((parts) => parts.map(([text]) => text).join("")), [
        `1+ working ${work.any}`,
        `2+ at once ${work.together}`,
        `peak ${Math.max(...work.minutes)}`,
      ]);
    }
    for (const form of /** @type {const} */ (["long", "full", "short"])) {
      const cells = STRIPS[form];
      const rows = (said?.lines ?? []).map(({ strip, worked, waited, wrote }) => [strip && plain(strip[form]), ...plain([worked, waited, wrote])]);
      const expected = at.timeline[form];
      assert.equal(axis(cells), expected.axis);
      assert.deepEqual(rows, expected.rows);
      const counted = expected.counted === null ? [] : [`\nin ${expected.counted}`];
      assert.deepEqual(said?.total.map((/** @type {any} */ [total]) => plain([total])[0]) ?? [], expected.total);
      assert.deepEqual((said?.total ?? []).flatMap(([, ...rest]) => rest.map(([text]) => text)), counted);
      // One legend for the three, of which app.css shows one.
      const missing = said === null ? [] : expected.legend.filter((/** @type {any} */ item) => !said.legend.some((own) => JSON.stringify(plain(own)) === JSON.stringify(item)));
      assert.deepEqual(missing, []);
    }
  });

  test(`PAUSES says what the terminal's says: ${at.name}`, () => {
    const { setup, pane } = paneOf(at);
    const expected = at.pauses;
    assert.deepEqual(COLUMNS.map(({ label, align }) => [label, align]), expected.columns);
    const said = pausesPane(pane.table, setup);
    const shut = pausesPane(pane.table, setup, false);
    assert.deepEqual(shut, said === null ? null : { ...said, rows: [] }, "closed it says all but the rows");
    assert.deepEqual(said?.minutes ?? null, expected.minutes);
    // Its line has the times and what the terminal's title adds, but the order.
    const hints = expected.hints.map((/** @type {string[]} */ [text]) => (text ?? "").replace(" · ", ""));
    const [counts, gap] = [hints.at(-2), hints.length > 2 ? hints[0] : null];
    const times = (expected.summary ?? []).map((/** @type {string[]} */ [text]) => text).join("");
    const line = (said?.head ?? []).map(([text]) => text).join("");
    assert.equal(line, said === null ? "" : [times, counts ?? "No pauses recorded", gap].filter((part) => part).join(" · "));
    // The page has the mark of a state and of a name in a segment of its own.
    const marked = COLUMNS.flatMap(({ id }, index) => (id === "kind" || id === "agent" ? [index] : []));
    const whole = (/** @type {readonly import("../cells.js").Seg[]} */ segs, /** @type {number} */ index) => (marked.includes(index) ? [[segs.map(([text]) => text).join(""), ...plain(segs)[0]?.slice(1) ?? []]] : plain(segs));
    assert.deepEqual((said?.rows ?? []).map(({ cells }) => cells.map(whole)), expected.rows);
  });

  test(`each live line of TIMELINE and PAUSES leads to a row that can be chosen: ${at.name}`, () => {
    const { pane, setup } = paneOf(at);
    const found = pane.rows.flatMap((row) => (row.kind === "agent" && row.found ? [row.row_id] : []));
    assert.deepEqual((timelinePane(pane.table)?.lines ?? []).flatMap(({ row_id }) => row_id ?? []), found);
    for (const { row_id, cells } of pausesPane(pane.table, setup)?.rows ?? []) {
      if (cells[4]?.[0]?.[0] === "ended") assert.equal(row_id, null);
      else assert.ok(row_id !== null && found.includes(row_id), row_id ?? "missing session link");
    }
  });

  test(`a host lists every agent on that process and links only direct matches: ${at.name}`, () => {
    const { pane, setup, snapshot } = paneOf(at);
    const list = (/** @type {string | null} */ key) => resourcesPane(pane.table, setup.home, at.now_ms, "cpu", true, key);
    for (const { key, host, row_id } of list(null)?.rows ?? []) {
      const expected = snapshot.agents.filter((agent) => keyOf(agent.owner) === key);
      const matches = expected.map((a) => a.row_id).filter((id) => pane.rows.some((r) => r.kind === "agent" && r.found && r.row_id === id));
      if (expected.length <= 1) {
        assert.equal(row_id, matches[0] ?? null);
        assert.equal(host, null);
        continue;
      }
      assert.equal(host, expected[0]?.owner.pid);
      const agents = list(key);
      assert.equal(agents?.showing?.key, key);
      assert.equal(agents.rows.length, expected.length);
      assert.deepEqual(agents.rows.flatMap(({ row_id }) => row_id ?? []).sort(), matches.sort());
    }
  });

  test(`PROJECTS and RESOURCES say what the terminal's say: ${at.name}`, () => {
    const { setup, pane } = paneOf(at);
    const text = (/** @type {readonly import("../cells.js").Seg[]} */ segs) => segs.map(([said]) => said).join("");
    const byProject = /** @type {const} */ (["worked", "wrote", "waited"]);
    const lists = [
      ...byProject.map((order) => ({ order, expected: at.projects[order], pane: (/** @type {boolean} */ open) => projectsPane(pane.table, setup.home, at.now_ms, order, open) })),
      ...(at.project_sessions ? byProject.map((order) => ({
        order, expected: at.project_sessions[order],
        pane: (/** @type {boolean} */ open) => projectsPane(pane.table, setup.home, at.now_ms, order, open, folderKey(at.project_sessions.folder)),
      })) : []),
      ...(/** @type {const} */ (["cpu", "mem"])).map((order) => ({ order, expected: at.resources[order], pane: (/** @type {boolean} */ open) => resourcesPane(pane.table, setup.home, at.now_ms, order, open) })),
    ];
    for (const { order, expected, pane } of lists) {
      const said = pane(true);
      assert.deepEqual(pane(false), said === null ? null : { ...said, rows: [] }, "closed it says all but the rows");
      if (said === null) {
        assert.deepEqual(expected.rows, []);
        continue;
      }
      // The terminal's title says it after a dot, and its first line the order.
      const [first, ...rest] = expected.sums;
      assert.deepEqual(said.head, [[first[0].slice(" · ".length), ...first.slice(1)], ...rest]);
      assert.deepEqual(said.columns.map(({ id, label }) => (id === order ? `${label}↓` : label)), expected.columns);
      const state = said.columns.findIndex(({ id }) => id === "agents");
      // The page has the mark of a state in a segment of its own.
      const whole = (/** @type {readonly import("../cells.js").Seg[]} */ segs, /** @type {number} */ index) =>
        index === state && segs[1] !== undefined ? [[text(segs), ...segs[1].slice(1)]] : plain(segs);
      assert.deepEqual(said.rows.map(({ cells }) => cells.map(whole)), expected.rows);
    }
  });

  test(`EVENTS, HELPERS and COVERAGE say what the terminal's cards say: ${at.name}`, () => {
    const { snapshot, setup } = paneOf(at);
    const cards = at.cards;
    assert.deepEqual(cardTitle("EVENTS", null), cards.events_title);
    assert.deepEqual(eventLines(snapshot, setup.providers, at.now_ms).map(plain), cards.events);
    assert.deepEqual(cardTitle("HELPERS", "not counted as agents"), cards.helpers_title);
    assert.deepEqual(helperLines(snapshot).map(plain), cards.helpers);
    assert.deepEqual(coverageTitle(snapshot), cards.coverage_title);
    assert.deepEqual(
      coverageLines(snapshot, setup.providers, at.interval_ms).map(plain),
      cards.coverage,
    );
  });
}

test("HOST names a single request, keeping the aggregate and unfamiliar requests generic", () => {
  const { snapshot, setup } = paneOf(CELLS.cases[0]);
  const end = snapshot.captured_at_ms;
  const pid = 41230;
  const requests = ["approval", "question", "dialog", "future"];
  const agents = snapshot.agents.map((agent) => agent.owner.pid === pid
    ? { ...agent, activity: "waiting", waiting_for: requests.shift() ?? null, activity_since_ms: end - 60_000 } : agent);
  const { table } = agentsPane({ ...snapshot, agents }, setup, end, false);
  const host = resourcesPane(table, setup.home, end, "cpu", true)?.rows.find((row) => row.host === pid);
  assert.ok(host);
  const children = resourcesPane(table, setup.home, end, "cpu", true, host.key);
  const labels = children?.rows.map((row) => row.cells[0]?.map(([text]) => text).join("").replace(/ +/g, " "));
  assert.deepEqual(labels?.sort(), ["◆ answer 1m", "◆ approve 1m", "◆ dialog 1m", "◆ waiting 1m"]);
  assert.ok(host.cells.some((parts) => parts.some(([text]) => text.includes("waiting"))));
});

test("WORKED and WAITED keep their compact format from one hour on", () => {
  const hour = totalsOf({ ...together(), worked: 3_599_999, waited: 3_600_000 });
  assert.equal(hour.worked[0], "59m59s");
  assert.equal(hour.waited[0], "1h00");
  const sum = totalsOf({ ...together(), worked: 11.5 * 3_600_000 });
  assert.equal(sum.worked[0], "11h");
});

test("TIMELINE reads the same seconds it shows after adding up separate waits", () => {
  const at = CELLS.cases.find((/** @type {{name: string}} */ entry) => entry.name === "pauses");
  const lines = timelinePane(paneOf(at).pane.table)?.lines ?? [];
  const row = lines.find(({ strip, waited }) => strip && waited[0] === "6m01s");
  assert.equal(row?.worked[0], "8m59s");
  assert.match(row?.strip?.spoken ?? "", /working 8m59s, waiting 6m01s/);
});

test("TIMELINE spells out brief work and waits for screen readers", () => {
  const at = CELLS.cases.find((/** @type {{name: string}} */ entry) => entry.name === "pauses");
  const lines = timelinePane(paneOf(at).pane.table)?.lines ?? [];
  const row = lines.find(({ strip, worked, waited }) => strip && worked[0] === "<1s" && waited[0] === "<1s");
  assert.match(row?.strip?.spoken ?? "", /working less than one second/);
  assert.match(row?.strip?.spoken ?? "", /waiting less than one second/);
});

test("ended PAUSES keep the last sighting in the peak and filter by the fields still known", () => {
  const { snapshot, setup } = paneOf(CELLS.cases[0]);
  const end = snapshot.captured_at_ms;
  const last = end - 60_000;
  const ended = snapshot.ended_sessions.map((session, i) => ({
    ...session, name: i === 0 ? "Arch\u202eive" : "Copy", project: "/work/report", worktree_of: "/src/calendar",
    last_seen_ms: last, timeline: [{ activity: "waiting", since_ms: last, waiting_for: null }],
  }));
  assert.equal(ended.length, 2);
  const closed = { ...snapshot, agents: [], ended_sessions: ended };
  const show = (filter = "") => pausesPane(agentsPane(closed, setup, end, false, undefined, filter).table, setup);
  const all = show();
  assert.deepEqual(all?.minutes, [...Array(59).fill(0), 2]);
  assert.match(all?.head.map(([text]) => text).join("") ?? "", /waiting 0s · two or more at once 0s · peak 2/);
  const one = show("archiVE report Calendar ended");
  assert.deepEqual(one?.rows.map(({ row_id, cells }) => [row_id, cells.slice(0, 5).map((parts) => parts.map(([text]) => text).join(""))]), [[null, ["0s", "◆ waiting", "1m?", "▼ Archive", "ended"]]]);
  assert.deepEqual(show("▼")?.rows, all?.rows);
  assert.equal(show("archive missing"), null);
});

test("PAUSES keeps each request with its own wait and leaves unknown reasons generic", () => {
  const { snapshot, setup } = paneOf(CELLS.cases[0]);
  const end = snapshot.captured_at_ms;
  const session = snapshot.ended_sessions[0];
  const timeline = ["dialog", "future_value", "approval", "question"].flatMap((waiting_for, i) => [
    { activity: "waiting", since_ms: end - (10 - 2 * i) * 60_000, waiting_for },
    { activity: "working", since_ms: end - (9 - 2 * i) * 60_000, waiting_for: null },
  ]);
  const closed = { ...snapshot, agents: [], ended_sessions: [{ ...session, last_seen_ms: end, timeline }] };
  const page = pausesPane(agentsPane(closed, setup, end, false).table, setup);
  assert.deepEqual(page?.rows.map(({ cells }) => cells[1].map(([text]) => text).join("")),
    ["◆ answer", "◆ approve", "◆ waiting", "◆ dialog"]);
});

test("PAUSES keeps the request on an earlier wait beside what the session needs at the scan", () => {
  const { snapshot, setup } = paneOf(CELLS.cases[0]);
  const end = snapshot.captured_at_ms;
  for (const waiting_for of ["question", "future_value", null]) {
    const timeline = [
      { activity: "waiting", since_ms: end - 120_000, waiting_for: "approval" },
      { activity: "working", since_ms: end - 60_000, waiting_for: null },
      { activity: "waiting", since_ms: end - 10_000, waiting_for },
    ];
    const agent = { ...snapshot.agents[0], activity: "waiting", waiting_for, timeline };
    const live = { ...snapshot, agents: [agent], ended_sessions: [] };
    const page = pausesPane(agentsPane(live, setup, end, false).table, setup);
    const now = waiting_for === "question" ? "answer" : "waiting";
    assert.deepEqual(page?.rows.map(({ cells }) => [1, 4].map((i) => cells[i].map(([text]) => text).join(""))),
      [["◆ approve", now], [`◆ ${now}`, now]]);
  }
});

test("PAUSES keeps the same rows as the demo clock moves or a live wait grows", () => {
  const { snapshot, setup } = paneOf(CELLS.cases[0]);
  const start = snapshot.captured_at_ms;
  /** @param {number} now @param {boolean} demo */
  const keys = (now, demo) => {
    const clock = demo ? now : start;
    const timeline = [
      { activity: "waiting", since_ms: clock - 240_000, waiting_for: "approval" },
      { activity: "working", since_ms: clock - 120_000, waiting_for: null },
      { activity: "waiting", since_ms: clock - 60_000, waiting_for: "question" },
    ];
    const agent = { ...snapshot.agents[0], activity: "waiting", activity_since_ms: clock - 60_000, waiting_for: "question", timeline };
    const scan = { ...snapshot, captured_at_ms: now, agents: [agent], ended_sessions: [] };
    const { table } = agentsPane(scan, setup, now, false);
    const rows = pausesPane(table, { ...setup, demo })?.rows ?? [];
    return rows.map(({ key }) => key);
  };
  for (const demo of [true, false]) {
    const first = keys(start, demo);
    assert.equal(new Set(first).size, 2);
    assert.deepEqual(keys(start + 1_000, demo), first);
  }
});

test("PAUSES finds simultaneous waits at the edges of a minute and at the scan", () => {
  const { pane: { table }, setup } = paneOf(CELLS.cases[0]);
  const { snapshot } = table;
  const end = snapshot.captured_at_ms;
  const histories = [
    [{ activity: "waiting", since_ms: end - 60_001, waiting_for: null }, { activity: "working", since_ms: end - 30_000, waiting_for: null }],
    [{ activity: "waiting", since_ms: end - 30_000, waiting_for: null }],
    [{ activity: "waiting", since_ms: end, waiting_for: null }],
    [{ activity: "suspended", since_ms: end - 180_000, waiting_for: null }],
  ];
  const agents = snapshot.agents.map((agent, i) => ({ ...agent, timeline: histories[i] ?? [] }));
  const shown = pausesPane({ ...table, snapshot: { ...snapshot, agents } }, setup);
  assert.deepEqual(shown?.minutes, [...Array(58).fill(0), 1, 2]);
  assert.match(shown?.head.map(([text]) => text).join("") ?? "", /waiting 1m · two or more at once 0s · peak 2/);
});

test("TIMELINE distinguishes one second from a millisecond less", () => {
  const { table } = paneOf(CELLS.cases[0]).pane;
  const { snapshot } = table;
  const end = snapshot.captured_at_ms;
  const timeline = [
    { activity: "working", since_ms: end - 1999, waiting_for: null },
    { activity: "waiting", since_ms: end - 1000, waiting_for: null },
    { activity: "idle", since_ms: end, waiting_for: null },
  ];
  const agents = snapshot.agents.map((agent) => ({ ...agent, timeline }));
  const row = timelinePane({ ...table, snapshot: { ...snapshot, agents } })?.lines.find((line) => line.strip);
  assert.equal(row?.worked[0], "<1s");
  assert.equal(row?.waited[0], "1s");
  assert.equal(row?.strip?.spoken, "working less than one second, waiting 1s");
});

test("TIMELINE adds separate waits in one cell and breaks ties in legend order", () => {
  const { snapshot, setup } = paneOf(CELLS.cases[0]);
  const end = snapshot.captured_at_ms;
  // The first minute splits evenly, as does the full three-minute cell.
  const timeline = [
    { activity: "waiting", since_ms: end - 180_000 },
    { activity: "working", since_ms: end - 165_000 },
    { activity: "waiting", since_ms: end - 135_000 },
    { activity: "working", since_ms: end - 120_000 },
    { activity: "waiting", since_ms: end - 60_000 },
    { activity: "failed", since_ms: end },
  ];
  const agent = { ...snapshot.agents[0], activity: "failed", timeline: timeline.map((part) => ({ ...part, waiting_for: null })) };
  const { table } = agentsPane({ ...snapshot, agents: [agent] }, setup, end);
  const strip = timelinePane(table)?.lines.find((line) => line.strip)?.strip;
  assert.ok(strip);
  const text = (/** @type {readonly import("../cells.js").Seg[]} */ parts) => parts.map(([mark]) => mark).join("");
  assert.equal(text(strip.long), " ".repeat(95) + "▆▆▆◆◆");
  assert.equal(text(strip.full), " ".repeat(57) + "◆▆◆");
  assert.equal(text(strip.short), " ".repeat(19) + "◆");
});

test("TIMELINE's legend names a state that only a shorter strip draws", () => {
  const { pane } = paneOf(CELLS.cases[0]);
  const { snapshot } = pane.table;
  const start = snapshot.captured_at_ms - 3_600_000;
  const waits = [
    { activity: "idle", since_ms: start, waiting_for: null },
    { activity: "waiting", since_ms: start + 20_000, waiting_for: null },
    { activity: "working", since_ms: start + 52_000, waiting_for: null },
  ];
  const agents = snapshot.agents.map((agent) => ({ ...agent, timeline: waits }));
  const said = timelinePane({ ...pane.table, snapshot: { ...snapshot, agents } });
  const { strip } = said?.lines.find((line) => line.strip !== null) ?? {};
  const waiting = (/** @type {readonly import("../cells.js").Seg[]} */ segs) => segs.some(([text]) => text.includes("◆"));
  assert.deepEqual([strip?.long, strip?.full, strip?.short].map((segs) => waiting(segs ?? [])), [false, true, false]);
  assert.ok(said?.legend.some(waiting));
});
