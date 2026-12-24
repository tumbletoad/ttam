import assert from "node:assert/strict";
import { test } from "node:test";
import { clock } from "../cells.js";
import { readSetup, readSnapshotAnswer } from "../reader.js";
import { NOTHING } from "../selection.js";
import { present } from "../view.js";
import { SETUP, START_MS, snapshotBody } from "./fakes.js";

const UTC = () => 0;

function setup() {
  const read = readSetup(SETUP);
  assert.ok(read.ok);
  return read.value;
}

/** @param {{ captured_at_ms: number }} at @param {(snapshot: any) => void} [change] */
function line(at, change = () => {}) {
  const body = JSON.parse(snapshotBody(at));
  change(body.snapshot);
  const read = readSnapshotAnswer(JSON.stringify(body));
  assert.ok(read.ok, read.ok ? "" : read.error);
  return read.value;
}

/** The text of a row's cell, or of a group's title. @param {any} row @param {string} [column] */
const textOf = (row, column) => (column === undefined ? row.title : row.cells[column].segs).map((/** @type {any} */ seg) => seg[0]).join("");

/** @type {import("../client.js").Shown[]} */
const STATES = ["no_token", "stopped", "unreadable", "disconnected", "connecting", "stale", "settling", "live"];

test("End follows the chosen session's latest actions, even when focus moves", () => {
  const view = { setup: { ...setup(), graceful: true }, now_ms: START_MS, actions: true };
  for (const actions of [["end"], [], ["something-else"], ["another", "end"]]) {
    const held = line({ captured_at_ms: START_MS }, (s) => {
      s.agents[0].actions = actions;
      s.agents[1].actions = actions.includes("end") ? [] : ["end"];
    });
    const [chosen, focus] = held.snapshot.agents;
    const selection = { ...NOTHING, chosen: chosen.row_id, focus: focus.row_id };
    const details = present({ ...view, state: "live", line: held }, UTC, selection).details;
    assert.ok(details);
    const available = actions.includes("end");
    const check = { label: "Check if TTAM can end it…", force: false };
    const offered = available ? { label: "End session…", force: true } : check;
    assert.deepEqual(details.buttons, offered);
    const pid = details.sections.flatMap((s) => s.fields).find(([name]) => name === "pid");
    assert.equal(pid?.[1].includes(" · cannot end"), !actions.includes("end"));
    assert.deepEqual(present({ ...view, state: "stale", line: held }, UTC, selection).details?.buttons, offered);
    for (const state of /** @type {const} */ (["stale", "settling"])) {
      const line = { ...held, settling: true };
      assert.deepEqual(present({ ...view, state, line }, UTC, selection).details?.buttons, check);
    }
    assert.deepEqual(present({ ...view, state: "disconnected", line: held }, UTC, selection).details?.buttons, check);
    assert.equal(present({ ...view, actions: false, state: "live", line: held }, UTC, selection).details?.buttons, null);
  }
});

test("each state says what it is, and a held snapshot stays dated in every state", () => {
  const held = line({ captured_at_ms: START_MS });
  const texts = new Set();
  for (const state of STATES) {
    const text = present({ state, line: held, setup: setup(), now_ms: START_MS }, UTC);
    assert.equal(text.state, state);
    texts.add(text.status);
    assert.equal(text.captured, "Snapshot of 08:30:00", state);
    assert.ok((text.pane?.rows.length ?? 0) > 0, state);
  }
  assert.equal(texts.size, STATES.length);
  assert.equal(present({ state: "no_token", line: null, setup: null, now_ms: START_MS }, UTC).status, "Open the link printed by ttam web.");
});

test("the version names the build and the demo, and nothing shows before a snapshot", () => {
  const text = present({ state: "live", line: null, setup: setup(), now_ms: START_MS }, UTC);
  assert.equal(text.version, "ttam 0.1.0-alpha.1 (0123456789ab), demo");
  assert.equal(text.captured, "");
  assert.equal(text.bar, null);
  assert.equal(text.pane, null);
  assert.equal(present({ state: "connecting", line: null, setup: null, now_ms: START_MS }, UTC).version, "");
});

test("a snapshot older than the setup's bound reads stale, with its age in place of the clock", () => {
  const held = line({ captured_at_ms: START_MS });
  const fresh = present({ state: "live", line: held, setup: setup(), now_ms: START_MS + 3000 }, UTC);
  assert.equal(fresh.stale, false);
  assert.deepEqual(fresh.bar?.right.at(-1)?.segs, [["●", "green", "drawn"], [" 08:30:03", "bright", "bold"]]);
  const old = present({ state: "stale", line: held, setup: setup(), now_ms: START_MS + 3001 }, UTC);
  assert.equal(old.stale, true);
  assert.deepEqual(old.bar?.right.at(-1)?.segs, [["● stale 3s", "red", "bold", "sign:●"]]);
});

test("a provider the page does not know keeps its raw id, after the known ones", () => {
  const held = line({ captured_at_ms: START_MS }, (snapshot) => {
    for (const agent of snapshot.agents) {
      if (agent.row_id === "codex-personal-garden") {
        agent.provider = "gemini";
        agent.conversation.provider = "gemini";
        agent.profile = "gemini";
      }
    }
  });
  const pane = present({ state: "live", line: held, setup: setup(), now_ms: START_MS }, UTC).pane;
  assert.ok(pane !== null);
  const groups = pane.rows.filter((row) => row.kind === "group");
  assert.equal(groups.at(-1)?.provider, "gemini");
  assert.deepEqual(groups.at(-1)?.kind === "group" && groups.at(-1)?.title.slice(0, 2), [
    ["▍", "provider-gemini", "drawn"],
    ["gemini", "provider-gemini", "bold"],
  ]);
  const garden = pane.rows.find((row) => row.kind === "agent" && row.row_id === "codex-personal-garden");
  assert.equal(garden?.provider, "gemini");
});

test("an error the page does not know is named an error", () => {
  const held = line({ captured_at_ms: START_MS }, (snapshot) => {
    for (const agent of snapshot.agents) {
      if (agent.row_id === "codex-personal-garden") agent.failure = "of_a_later_build";
    }
  });
  const pane = present({ state: "live", line: held, setup: setup(), now_ms: START_MS }, UTC).pane;
  const row = pane?.rows.find((row) => row.kind === "agent" && row.row_id === "codex-personal-garden");
  assert.ok(row?.kind === "agent");
  assert.equal(textOf(row, "last").trim(), "50m  error");
});

test("what a session asks that the page does not know leaves it waiting", () => {
  const held = line({ captured_at_ms: START_MS }, (snapshot) => {
    for (const agent of snapshot.agents) {
      if (agent.row_id === "claude-sdk-docs") agent.waiting_for = "of_a_later_build";
    }
  });
  const pane = present({ state: "live", line: held, setup: setup(), now_ms: START_MS }, UTC).pane;
  const row = pane?.rows.find((row) => row.kind === "agent" && row.row_id === "claude-sdk-docs");
  assert.ok(row?.kind === "agent");
  assert.equal(textOf(row, "state"), "◆ waiting 12m");
});

test("PROJECT holds a long path whole, under the home as `~`, for the browser to cut at its start", () => {
  const held = line({ captured_at_ms: START_MS }, (snapshot) => {
    for (const agent of snapshot.agents) {
      if (agent.row_id === "claude-ttam-ui") Object.assign(agent, { project: "/home/demo/Dev/Bookstore/docs/sdk/a-long-section/reference", branch: null });
    }
  });
  const pane = present({ state: "live", line: held, setup: setup(), now_ms: START_MS }, UTC).pane;
  const row = pane?.rows.find((row) => row.kind === "agent" && row.row_id === "claude-ttam-ui");
  assert.ok(row?.kind === "agent");
  assert.equal(textOf(row, "project"), "~/Dev/Bookstore/docs/sdk/a-long-section/reference");
});

test("the clock is local time on a 24-hour face", () => {
  assert.equal(clock(START_MS, UTC), "08:30:00");
  assert.equal(clock(START_MS + 59_999, () => 90), "10:00:59");
  assert.equal(clock(START_MS, () => -600), "22:30:00");
  assert.equal(clock(START_MS - 8.5 * 3_600_000, UTC), "00:00:00");
});

test("every pane shows, HELPERS and COVERAGE too", () => {
  const held = line({ captured_at_ms: START_MS });
  assert.ok(held.snapshot.helpers.length > 0, "the demo has helpers");
  const shown = present({ state: "live", line: held, setup: setup(), now_ms: START_MS }, UTC);
  assert.ok(shown.pane !== null && shown.plan !== null && shown.events !== null && shown.helpers !== null && shown.coverage !== null);
});

test("a closed list has its sums and no lines to keep up", () => {
  const held = line({ captured_at_ms: START_MS });
  const lists = (/** @type {boolean} */ open) => {
    const { projects, resources } = present({ state: "live", line: held, setup: setup(), now_ms: START_MS }, UTC, NOTHING, false, { projects: open, resources: open });
    return [projects, resources];
  };
  assert.deepEqual(lists(false), lists(true).map((list) => ({ ...list, rows: [] })));
  assert.deepEqual(lists(true).map((list) => list?.rows.length), [11, 15]);
});

test("a worktree shows its own folder even if the filter hides the other checkout with the same label", () => {
  const tree = { project: "/work/cedar", branch: "feature/web", worktree_of: "/work/team/portal" };
  for (const [other, always] of /** @type {const} */ ([
    [{ project: "/other/team/portal", branch: "feature/wide" }, true],
    [{ project: "/other/team/portal", branch: "fix/web" }, false],
  ])) {
    const held = line({ captured_at_ms: START_MS }, (snapshot) => {
      for (const agent of snapshot.agents) {
        if (agent.row_id === "claude-ttam-ui") Object.assign(agent, tree);
        if (agent.row_id === "claude-notes") Object.assign(agent, other);
      }
    });
    const page = present({ state: "live", line: held, setup: setup(), now_ms: START_MS }, UTC, NOTHING, false, { filter: "cedar" });
    assert.deepEqual(page.ids, ["claude-ttam-ui"]);
    const row = page.pane?.rows.find((item) => item.kind === "agent");
    assert.equal(row?.cells.project?.own?.always, always, other.branch);
  }
});

test("tied project sessions sort by name and then by identity, regardless of scan order", () => {
  const held = line({ captured_at_ms: START_MS }, (snapshot) => {
    const source = snapshot.agents.find((/** @type {any} */ a) => a.row_id === "claude-ttam-ui");
    snapshot.ended_sessions = [];
    // The matching names arrive in reverse ID order. Rust puts fullwidth Z
    // before emoji, including after a shared prefix outside the BMP.
    snapshot.agents = [
      ["a", "Zebra"], ["c", "Atlas"], ["b", "Atlas"],
      ["d", "📁💾"], ["e", "📁Ｚ"], ["f", "📁"], ["g", "Ｚ"], ["h", "📁Ａ"],
    ].map(([row_id, name]) => ({ ...source, row_id, name }));
  });
  const view = { state: /** @type {const} */ ("live"), line: held, setup: setup(), now_ms: START_MS };
  const project = present(view, UTC, NOTHING, false, { projects: true }).projects?.rows[0]?.key;
  assert.ok(project);
  for (const projects of /** @type {const} */ (["worked", "wrote", "waited"])) {
    const session = present(view, UTC, NOTHING, false, { projects: true, project, order: { projects } });
    assert.deepEqual(session.projects?.rows.map((row) => row.row_id), ["b", "c", "a", "g", "f", "h", "e", "d"], projects);
  }
});

test("PROJECTS shows the chosen project's sessions even behind a filter, and closes to the overall sums", () => {
  const view = { state: /** @type {const} */ ("live"), line: line({ captured_at_ms: START_MS }), setup: setup(), now_ms: START_MS };
  const filter = "absent-match";
  const all = present(view, UTC, NOTHING, false, { projects: true, filter });
  const project = all.projects?.rows[0]?.key;
  assert.ok(project);
  const reading = present(view, UTC, NOTHING, false, { projects: true, filter, project });
  assert.equal(reading.projects?.showing?.key, project);
  assert.equal(reading.projects?.rows.length, 2);
  assert.deepEqual(reading.ids, []);
  assert.ok(reading.projects?.rows.every((row) => row.row_id === null));
  const visible = present(view, UTC, NOTHING, false, { projects: true, project });
  const targets = visible.projects?.rows.map((row) => row.row_id);
  assert.ok(targets?.[0] && visible.ids.includes(targets[0]));
  assert.equal(targets[1], null, "ended");
  const closed = present(view, UTC, NOTHING, false, { projects: false, filter, project });
  assert.deepEqual(closed.projects, { ...all.projects, rows: [] });
});

test("a chosen parent left only for context loses its DETAILS and actions", () => {
  const view = { setup: setup(), now_ms: START_MS, line: line({ captured_at_ms: START_MS }), actions: true, state: /** @type {const} */ ("live") };
  const parent = { focus: "claude-ttam-ui", chosen: "claude-ttam-ui" };
  assert.ok(present(view, UTC, parent).details);
  const filtered = present(view, UTC, parent, false, { filter: "explore" });
  assert.ok(filtered.pane?.table.parentsOnly.size);
  assert.equal(filtered.details, null);
});

test("a child can be found by a surface label shown only on its ancestor", () => {
  const root = "claude-ttam-ui";
  const child = root + "-explore";
  const scout = root + "-scout";
  const held = line({ captured_at_ms: START_MS }, (snapshot) => {
    for (const agent of snapshot.agents.reverse()) {
      if (agent.row_id === root) agent.surface = "Cli";
      if (agent.row_id === child) agent.surface = "terminal";
      if (agent.row_id === scout) agent.surface = "tui";
    }
  });
  const view = { state: /** @type {const} */ ("live"), line: held, setup: setup(), now_ms: START_MS };
  const page = present(view, UTC, NOTHING, false, { filter: "scout cli" });
  assert.deepEqual(page.ids, [scout]);
  assert.deepEqual(page.pane?.rows.flatMap((row) => row.kind === "agent" ? [textOf(row, "surface")] : []), ["CLI", "", ""]);
  assert.deepEqual(present(view, UTC, NOTHING, false, { filter: "scout tui" }).ids, [scout]);
});

test("a filter leaves its matches to choose, and TIMELINE and PAUSES say that they follow it", () => {
  const held = (/** @type {object} */ change) => line({ captured_at_ms: START_MS }, (snapshot) => {
    Object.assign(snapshot.agents.find((/** @type {any} */ agent) => agent.row_id === "claude-ttam-ui-explore"), { activity: "waiting", surface: "tui", ...change });
  });
  const shown = (/** @type {string} */ filter, change = {}) => present({ state: "live", line: held(change), setup: setup(), now_ms: START_MS }, UTC, NOTHING, false, { filter });
  const titles = (/** @type {ReturnType<typeof present>} */ { timeline, pauses }) => [timeline, pauses].map((pane) => pane?.title.map(([text]) => text).join(""));
  const all = shown(" ");
  assert.deepEqual([all.ids.length, all.calling.length, all.found], [17, 3, ""]);
  assert.deepEqual(titles(all), ["TIMELINE · the last hour", "PAUSES · the last hour"]);
  const waits = shown("claude waiting");
  assert.deepEqual([waits.ids, waits.calling, waits.found], [all.calling, all.calling, "3 of 17 + 1 parent"]);
  const failed = shown("failed");
  assert.deepEqual([failed.ids.length, failed.calling], [1, failed.ids], "none of them waits");
  assert.deepEqual(titles(waits), ["TIMELINE · the last hour · filtered", "PAUSES · the last hour · filtered"]);
  // The word that SURFACE shows for the record's own.
  assert.deepEqual(shown("explore cli").ids, ["claude-ttam-ui-explore"]);
  // The parents of a match show where it belongs. They are not matches, also
  // where one waits.
  const child = shown("scout");
  assert.deepEqual([child.ids, child.calling, child.found], [["claude-ttam-ui-scout"], [], "1 of 17 + 2 parents"]);
  assert.equal(child.pane?.rows.filter((row) => row.kind === "agent").length, 3);
  assert.equal(shown("scout", { home_id: "another" }).found, "1 of 17", "a parent in another home");
  // The rest of the page is about every session, and leads only to one that shows.
  assert.deepEqual([child.bar, child.projects, child.resources], [all.bar, all.projects, all.resources]);
  const events = (/** @type {ReturnType<typeof present>} */ page) => page.events?.lines ?? [];
  assert.deepEqual(events(child).map((line) => line.segs), events(all).map((line) => line.segs));
  assert.ok(events(all).some((line) => line.row_id !== null));
  assert.ok(events(child).every((line) => line.row_id === null || line.row_id === "claude-ttam-ui-scout"));
});

test("what the pass waits for shows in the status, also before a snapshot, and in the bar in place of the clock", () => {
  const waiting = { subject: "codex:spare", since_ms: START_MS - 12_400 };
  const before = present({ state: "connecting", line: null, setup: setup(), now_ms: START_MS, actions: false, waiting }, UTC);
  assert.equal(before.status, "Connecting to ttam web. The pass is waiting 12 s for codex:spare.");
  const held = line({ captured_at_ms: START_MS - 9000 });
  const text = present({ state: "stale", line: held, setup: setup(), now_ms: START_MS, actions: false, waiting }, UTC);
  assert.deepEqual(text.bar?.right.at(-1)?.segs, [["◌ waiting 12 s for codex:spare", "yellow", "bold", "sign:◌"]]);
  assert.equal(text.stale, true, "the rows stay, dated");
});
