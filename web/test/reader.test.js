import assert from "node:assert/strict";
import { test } from "node:test";
import { read, readLine, readRefusal, readSetup, readSnapshotAnswer } from "../reader.js";
import { SETUP, fixture, snapshotBody, START_MS } from "./fakes.js";

const DEMO = fixture("tests/fixtures/json/snapshot-demo.json");

/** The lines ttam wrote in a recorded conversation. @param {string} name */
function ttamLines(name) {
  return fixture(`tests/fixtures/json/${name}`)
    .split("\n")
    .filter((row) => row !== "")
    .map((row) => JSON.parse(row))
    .filter((row) => row.from === "ttam" && typeof row.line === "string")
    .map((row) => row.line);
}

for (const name of ["query-usage-on.jsonl", "query-usage-off.jsonl"]) {
  test(`every line of ${name} reads as written`, () => {
    const types = new Set();
    for (const text of ttamLines(name)) {
      const line = readLine(text);
      assert.ok(line.ok, line.ok ? "" : line.error);
      assert.ok(line.value !== null, "a type this version knows");
      assert.deepEqual(line.value, JSON.parse(text));
      types.add(line.value.type);
    }
    assert.ok(types.has("hello") && types.has("snapshot"));
  });
}

test("the demo snapshot reads as written", () => {
  const snapshot = read("Snapshot", JSON.parse(DEMO));
  assert.ok(snapshot.ok, snapshot.ok ? "" : snapshot.error);
  assert.deepEqual(snapshot.value, JSON.parse(DEMO));
  assert.ok(snapshot.value.agents.length > 0);
});

test("a snapshot answer is a snapshot line that answers no request", () => {
  const body = snapshotBody({ captured_at_ms: START_MS, settling: true });
  const answer = readSnapshotAnswer(body);
  assert.ok(answer.ok);
  assert.equal(answer.value.settling, true);
  assert.equal(answer.value.snapshot.captured_at_ms, START_MS);

  const answering = JSON.stringify({ ...JSON.parse(body), id: 7 });
  assert.deepEqual(readSnapshotAnswer(answering), { ok: false, error: "$.id: expected null" });
  for (const text of ttamLines("query-usage-on.jsonl").filter((t) => !t.includes('"snapshot"'))) {
    assert.equal(readSnapshotAnswer(text).ok, false, text);
  }
});

test("an unknown value of an open set is kept as it is", () => {
  const snapshot = JSON.parse(DEMO);
  const agent = snapshot.agents[0];
  Object.assign(agent, { provider: "gemini", kind: "swarm_worker", liveness: "inferred", activity: "dreaming" });
  agent.conversation.provider = "gemini";
  agent.actions = ["end", "invented"];
  snapshot.events[0].kind = "resumed";
  snapshot.diagnostics.push({ severity: "notice", source: "demo", message: "an invented note" });
  const read_ = read("Snapshot", snapshot);
  assert.ok(read_.ok, read_.ok ? "" : read_.error);
  const kept = read_.value.agents[0];
  assert.deepEqual(
    [kept?.provider, kept?.kind, kept?.liveness, kept?.activity, kept?.conversation.provider],
    ["gemini", "swarm_worker", "inferred", "dreaming", "gemini"],
  );
  assert.equal(read_.value.events[0]?.kind, "resumed");
  assert.deepEqual(kept?.actions, ["end", "invented"]);
  assert.equal(read_.value.diagnostics.at(-1)?.severity, "notice");
});

test("a field the schema does not name is dropped", () => {
  const snapshot = JSON.parse(DEMO);
  snapshot.surprise = { nested: true };
  snapshot.agents[0].debug = "<b>not shown</b>";
  const read_ = read("Snapshot", snapshot);
  assert.ok(read_.ok);
  assert.equal(Object.hasOwn(read_.value, "surprise"), false);
  assert.equal(Object.hasOwn(read_.value.agents[0] ?? {}, "debug"), false);
});

test("what the schema does not allow is a typed failure naming where", () => {
  /** @type {[string, (s: any) => void, RegExp][]} */
  const cases = [
    ["a missing field", (s) => delete s.agents[0].row_id, /^\$\.agents\[0\]: missing field row_id$/],
    ["a wrong type", (s) => (s.generation = "1"), /^\$\.generation: expected integer$/],
    ["a fraction", (s) => (s.collection_ms = 1.5), /^\$\.collection_ms: expected integer$/],
    ["an integer past 2^53-1", (s) => (s.captured_at_ms = 2 ** 53), /^\$\.captured_at_ms: above/],
    ["a negative count", (s) => (s.generation = -1), /^\$\.generation: below 0$/],
    ["a wrong schema version", (s) => (s.schema_version = 8), /^\$\.schema_version: expected 9$/],
    ["a missing event home", (s) => delete s.events[0].home_id, /^\$\.events\[0\]: missing field home_id$/],
    ["a null event row", (s) => (s.events[0].row_id = null), /^\$\.events\[0\]\.row_id: expected string$/],
    ["an empty row id", (s) => (s.agents[0].row_id = ""), /^\$\.agents\[0\]\.row_id: shorter than 1$/],
    ["a start with a leading zero", (s) => (s.agents[0].owner.started = "01"), /owner\.started: does not match/],
    ["a start past u64", (s) => (s.agents[0].owner.started = "18446744073709551616"), /owner\.started: does not match/],
    ["a start with a final newline", (s) => (s.agents[0].owner.started = "12\n"), /owner\.started: /],
    ["two load averages", (s) => (s.load_average = [1, 2]), /^\$\.load_average: fewer than 3 items$/],
    ["a null where null is not allowed", (s) => (s.host = null), /^\$\.host: expected string$/],
    ["an object where an open enum is", (s) => (s.agents[0].provider = { id: "x" }), /provider: matches no allowed/],
    ["an array where an object is", (s) => (s.agents[0].usage = []), /usage: expected object$/],
  ];
  for (const [name, spoil, error] of cases) {
    const snapshot = JSON.parse(DEMO);
    spoil(snapshot);
    const result = read("Snapshot", snapshot);
    assert.equal(result.ok, false, name);
    assert.match(result.ok ? "" : result.error, error, name);
  }
  for (const value of [null, 3, "text", [], undefined]) {
    assert.equal(read("Snapshot", value).ok, false);
  }
  assert.deepEqual(readLine("{not json"), { ok: false, error: "not JSON" });
  assert.deepEqual(readSnapshotAnswer(""), { ok: false, error: "not JSON" });
});

test("the setup answer reads, with a provider the page does not know", () => {
  const setup = readSetup(SETUP);
  assert.ok(setup.ok, setup.ok ? "" : setup.error);
  assert.deepEqual(JSON.parse(JSON.stringify(setup.value)), JSON.parse(SETUP));

  const raw = JSON.parse(SETUP);
  raw.providers.push({ id: "gemini", label: "Gemini", product: "Gemini CLI", title: "GEMINI", default_aliases: [] });
  const wider = readSetup(JSON.stringify(raw));
  assert.ok(wider.ok, wider.ok ? "" : wider.error);
  assert.equal(wider.value.providers.at(-1)?.id, "gemini");

  delete raw.stale_after_ms;
  assert.equal(readSetup(JSON.stringify(raw)).ok, false);
});

test("a refusal body is a known or unknown reason word", () => {
  assert.deepEqual(readRefusal("starting"), { ok: true, value: "starting" });
  assert.deepEqual(readRefusal("rate_limited"), { ok: true, value: "rate_limited" });
  for (const body of ["", "<html>busy</html>", "Starting", "starting\n"]) {
    assert.equal(readRefusal(body).ok, false, body);
  }
});

test("a line of a type this version does not know is skipped, and a known one is still checked", () => {
  assert.deepEqual(readLine(JSON.stringify({ id: null, type: "later", anything: [1] })), { ok: true, value: null });
  const waiting = { id: 7, type: "waiting", subject: "codex:spare", since_ms: 1_700_000_000_000 };
  assert.deepEqual(readLine(JSON.stringify(waiting)), { ok: true, value: waiting });
  assert.equal(readLine(JSON.stringify({ ...waiting, subject: 7 })).ok, false);
  assert.equal(readLine(JSON.stringify({ id: null, settling: false })).ok, false, "a line without a type");
});
