import assert from "node:assert/strict";
import { test } from "node:test";
import { createClient } from "../client.js";
import { ACCESS, ELSEWHERE, FINGERPRINT, OTHER_ACCESS, OTHER_RUN, OTHER_TOKEN, RUN, SETUP, TOKEN, clock, flush, snapshotBody, world } from "./fakes.js";

const STALE_AFTER_MS = 3000; // crates/ttam/tests/fixtures/web/setup-demo.json
const INTERVAL_MS = 1000;
/** What ttam web may take to write an answer, past a snapshot's wait. */
const ANSWER_MS = 10_000;
const MIB = 1024 * 1024;

/** A started client and its world. @param {Parameters<typeof world>[0]} [options] */
async function started(options) {
  const w = world(options);
  const client = createClient(w.deps);
  client.start(ACCESS);
  await flush();
  return { w, client };
}

/** A client that holds a live snapshot and waits `next_ms` for its next ask. */
async function live(next_ms = 1000, options = {}) {
  const { w, client } = await started(options);
  await w.setup();
  await w.snapshot({ next_ms, generation: 1 });
  assert.equal(w.view.state, "live");
  return { w, client };
}

test("setup first, then a snapshot, then the next ask exactly at Ttam-Next-Ms", async () => {
  const { w } = await started({ random: 0.999 });
  assert.equal(w.requests.length, 1);
  assert.equal(w.requests[0]?.path, "/api/setup");
  assert.equal(w.view.state, "connecting");
  await w.setup();
  assert.equal(w.requests.length, 2);
  assert.equal(w.requests[1]?.path, "/api/snapshot");
  assert.equal(w.view.setup.stale_after_ms, STALE_AFTER_MS);
  await w.snapshot({ next_ms: 700 });
  assert.equal(w.view.state, "live");
  await w.advance(699);
  assert.equal(w.requests.length, 2);
  await w.advance(1);
  assert.equal(w.requests.length, 3);
  assert.equal(w.last.path, "/api/snapshot");
});

test("every request carries the bearer and omits credentials, cache and referrer", async () => {
  const { w } = await live();
  await w.advance(1000);
  for (const { ask } of w.requests) {
    assert.equal(ask.credentials, "omit");
    assert.equal(ask.cache, "no-store");
    assert.equal(ask.referrerPolicy, "no-referrer");
    assert.equal(ask.method, "GET");
    assert.deepEqual(ask.headers, { Authorization: `Bearer ${TOKEN}` });
  }
  assert.equal(w.requests.length, 3);
});

/**
 * Each answer, what the page shows after it, and when it asks again (null:
 * never), with no jitter. Only an answer that carries the run's mark can say
 * something of the run; any other reads as the run not reached.
 * @type {[string, { status?: number, headers?: Record<string, string>, body?: string } | "network", string, number | null][]}
 */
const ANSWERS = [
  ["401", { status: 401, body: "token" }, "no_token", null],
  ["the run shutting down", { status: 503, headers: { "Ttam-Run": RUN }, body: "shutting_down" }, "stopped", null],
  ["the run starting", { status: 503, headers: { "Retry-After": "1", "Ttam-Run": RUN }, body: "starting" }, "connecting", 1000],
  ["the run starting without Retry-After", { status: 503, headers: { "Ttam-Run": RUN }, body: "starting" }, "connecting", 2000],
  ["an unknown 503 of the run", { status: 503, headers: { "Retry-After": "1", "Ttam-Run": RUN }, body: "rate_limited" }, "unreadable", 2000],
  ["a 500 of the run", { status: 500, headers: { "Ttam-Run": RUN }, body: "" }, "unreadable", 2000],
  ["a body of the run that is not JSON", { status: 200, headers: { "Ttam-Next-Ms": "500", "Ttam-Run": RUN }, body: "<html>" }, "unreadable", 2000],
  ["shutting down without a mark", { status: 503, body: "shutting_down" }, "disconnected", 2000],
  ["starting without a mark", { status: 503, headers: { "Retry-After": "1" }, body: "starting" }, "disconnected", 2000],
  ["a 500 without a mark", { status: 500, body: "" }, "disconnected", 2000],
  ["a 404 without a mark", { status: 404, body: "not_found" }, "disconnected", 2000],
  ["a redirect", { status: 302, headers: { Location: "/" }, body: "" }, "disconnected", 2000],
  ["a redirect the browser holds back", { status: 0, body: "" }, "disconnected", 2000],
  ["a mark that is not hex", { status: 503, headers: { "Ttam-Run": "fingerprint" }, body: "shutting_down" }, "no_token", null],
  ["a network failure", "network", "disconnected", 2000],
];

for (const route of ["setup", "snapshot"]) {
  for (const [name, answer, state, retry] of ANSWERS) {
    test(`on ${route}, ${name} shows ${state} and ${retry === null ? "never asks again" : `asks again after ${retry} ms`}`, async () => {
      const { w } = route === "setup" ? await started() : await live();
      if (route === "snapshot") await w.advance(1000);
      const held = w.view.line;
      assert.equal(w.last.path, `/api/${route}`);
      const asked = w.requests.length;
      if (answer === "network") await w.fail();
      else await w.reply(answer);
      assert.equal(w.view.state, state);
      assert.equal(w.view.line, held, "the last rows stay");
      if (retry === null) {
        await w.advance(120_000);
        assert.equal(w.requests.length, asked);
        return;
      }
      await w.advance(retry - 1);
      assert.equal(w.requests.length, asked);
      await w.advance(1);
      assert.equal(w.requests.length, asked + 1);
      assert.equal(w.last.path, `/api/${route}`);
    });
  }
}

test("a snapshot without Ttam-Next-Ms or with a wrong id cannot be read", async () => {
  const { w } = await started();
  await w.setup();
  await w.reply({ status: 200, headers: { "Ttam-Next-Ms": "500", "Ttam-Run": RUN }, body: JSON.stringify({ id: null }) });
  assert.equal(w.view.state, "unreadable");
  await w.advance(2000);
  await w.snapshot({ next_ms: 500 });
  assert.equal(w.view.state, "live");
  await w.advance(500);
  await w.reply({ status: 200, headers: { "Ttam-Run": RUN }, body: snapshotBody({ captured_at_ms: w.now }) });
  assert.equal(w.view.state, "unreadable");
});

test("a snapshot without a mark is not shown, and the run's next one is", async () => {
  const { w } = await live(1000);
  const held = w.view.line;
  await w.advance(2000);
  await w.reply({ status: 200, headers: { "Ttam-Next-Ms": "500" }, body: snapshotBody({ captured_at_ms: w.now, generation: 7 }) });
  assert.equal(w.view.state, "disconnected");
  assert.equal(w.view.line, held, "the run's own rows stay");
  await w.advance(2000);
  await w.snapshot({ generation: 8 });
  assert.equal(w.view.state, "live");
  assert.equal(w.view.line.snapshot.generation, 8);
});

test("an answer with a mark that is not the link's run ends the link: it is forgotten and the token is sent no more", async () => {
  for (const route of ["setup", "snapshot"]) {
    // Another run's mark, the link's fingerprint itself, which anyone with
    // the link has, and the run's own mark in capitals.
    for (const run of [OTHER_RUN, FINGERPRINT, RUN.toUpperCase()]) {
      const { w, client } = route === "setup" ? await started() : await live(1000);
      if (route === "snapshot") await w.advance(1000);
      const held = w.view.line;
      if (route === "setup") await w.setup(w.last, SETUP, run);
      else await w.snapshot({ generation: 7, run });
      assert.equal(w.view.state, "no_token", `${route} ${run}`);
      assert.equal(w.view.line, held, "nothing of the other program shows");
      assert.equal(w.state.forgotten, 1);
      const asked = w.requests.length;
      await w.advance(60_000);
      client.hide();
      client.show();
      await w.advance(60_000);
      assert.equal(w.requests.length, asked, "no request carries the token again");
    }
  }
});

test("the head of an answer ends the link, whatever becomes of its body", async () => {
  for (const [reply, forgotten] of /** @type {const} */ ([
    [{ status: 200, headers: { "Ttam-Next-Ms": "500", "Ttam-Run": OTHER_RUN } }, 1],
    [{ status: 401 }, 1],
  ])) {
    for (const body of ["fails", "never ends"]) {
      const { w, client } = await live(1000);
      await w.advance(1000);
      let cancelled = false;
      const stream = new ReadableStream({
        pull(controller) {
          if (body === "fails") controller.error(new TypeError("network error"));
          return new Promise(() => {});
        },
        cancel() {
          cancelled = true;
        },
      });
      await w.reply({ ...reply, body: stream });
      assert.equal(w.view.state, "no_token", `${reply.status}, a body that ${body}`);
      assert.equal(w.state.forgotten, forgotten);
      if (body === "never ends") assert.ok(cancelled, "the body is not waited for");
      const asked = w.requests.length;
      await w.advance(60_000);
      client.hide();
      client.show();
      await w.advance(60_000);
      assert.equal(w.requests.length, asked, "no request carries the token again");
    }
  }
});

test("a refused token ends the link without a look at the mark beside it", async () => {
  const { w, client } = await live(1000);
  await w.advance(1000);
  let hashed = 0;
  w.deps.digest = async () => {
    hashed += 1;
    throw new Error("no hash");
  };
  await w.reply({ status: 401, headers: { "Ttam-Run": OTHER_RUN }, body: "token" });
  assert.equal(w.view.state, "no_token");
  assert.equal(w.state.forgotten, 1);
  assert.equal(hashed, 0);
  const asked = w.requests.length;
  client.hide();
  client.show();
  await w.advance(60_000);
  assert.equal(w.requests.length, asked, "no request carries the token again");
});

/**
 * A live client whose next mark is hashed only when the test says so, and
 * what lets that hash end.
 */
async function hashing() {
  const w = world();
  const { digest } = w.deps;
  /** @type {(() => void)[]} */
  const waiting = [];
  let held = false;
  w.deps.digest = async (text) => {
    if (held) await new Promise((resolve) => waiting.push(() => resolve(undefined)));
    return digest(text);
  };
  const client = createClient(w.deps);
  client.start(ACCESS);
  await flush();
  await w.setup();
  await w.snapshot({ next_ms: 1000 });
  await w.advance(1000);
  held = true;
  await w.snapshot({ generation: 7, run: OTHER_RUN });
  assert.equal(w.view.state, "live", "the mark is not hashed yet");
  const finish = async () => {
    for (const end of waiting.splice(0)) end();
    await flush();
  };
  return { w, client, finish };
}

test("another program's mark, known only after the tab hid, still ends the link", async () => {
  const { w, client, finish } = await hashing();
  client.hide();
  await finish();
  assert.equal(w.view.state, "no_token");
  assert.equal(w.state.forgotten, 1);
  const asked = w.requests.length;
  client.show();
  await w.advance(60_000);
  assert.equal(w.requests.length, asked, "showing the tab sends the token no more");
});

test("another program's mark, known only after the same link came again, ends that link too", async () => {
  const { w, client, finish } = await hashing();
  client.start({ ...ACCESS });
  await flush();
  const asked = w.requests.length;
  await finish();
  assert.equal(w.view.state, "no_token");
  assert.equal(w.state.forgotten, 1);
  assert.equal(w.open.length, 0, "the request under way is ended");
  await w.advance(60_000);
  assert.equal(w.requests.length, asked);
});

test("another program's mark for the link before does not end a new link", async () => {
  const { w, client, finish } = await hashing();
  client.start(ELSEWHERE);
  await flush();
  await finish();
  assert.equal(w.view.state, "connecting");
  assert.equal(w.state.forgotten, 0);
  assert.equal(w.last.path, "/api/setup");
  assert.equal(w.last.ask.headers.Authorization, `Bearer ${OTHER_TOKEN}`);
});

test("a setup answer with the link's token and another run's mark is not taken", async () => {
  const { w } = await started();
  await w.setup(w.last, SETUP, OTHER_RUN);
  assert.equal(w.view.setup, null, "no setup of another run");
  assert.ok(w.requests.every((request) => request.path === "/api/setup"), "never a snapshot");
});

test("a refusal without a mark shows the neutral state, and the run's next answer shows data again", async () => {
  for (const body of ["shutting_down", "starting"]) {
    const { w } = await live(1000);
    await w.advance(1000);
    await w.reply({ status: 503, headers: { "Retry-After": "1" }, body });
    assert.equal(w.view.state, "disconnected", body);
    await w.advance(2000);
    assert.equal(w.last.path, "/api/snapshot");
    await w.snapshot({ generation: 9 });
    assert.equal(w.view.state, "live", body);
    assert.equal(w.view.line.snapshot.generation, 9);
  }
});

test("a request with no answer ends after the server's own bound, and the page asks again", async () => {
  const { w } = await live(1000);
  await w.advance(1000);
  const hung = w.last;
  await w.advance(STALE_AFTER_MS + ANSWER_MS - 1);
  assert.equal(w.view.state, "stale");
  assert.equal(hung.done, false);
  await w.advance(1);
  assert.equal(hung.ask.signal.aborted, true);
  assert.equal(w.view.state, "disconnected");
  await w.advance(2000);
  await w.snapshot({ generation: 2 });
  assert.equal(w.view.state, "live");

  const { w: setup } = await started();
  await setup.advance(ANSWER_MS - 1);
  assert.equal(setup.view.state, "connecting");
  await setup.advance(1);
  assert.equal(setup.view.state, "disconnected");
  await setup.advance(2000);
  assert.equal(setup.last.path, "/api/setup");
});

test("an answer is read no further than 8 MiB", async () => {
  const { w } = await live(1000);
  await w.advance(1000);
  let pulled = 0;
  let cancelled = false;
  const endless = new ReadableStream({
    pull(controller) {
      pulled += 1;
      controller.enqueue(new Uint8Array(MIB).fill(0x20));
    },
    cancel() {
      cancelled = true;
    },
  });
  await w.reply({ status: 200, headers: { "Ttam-Next-Ms": "500", "Ttam-Run": RUN }, body: endless });
  for (let i = 0; i < 20 && w.view.state === "live"; i += 1) await flush();
  assert.equal(w.view.state, "unreadable");
  assert.ok(pulled <= 10, `${pulled} MiB pulled`);
  assert.ok(cancelled);
  await w.advance(2000);
  assert.equal(w.last.path, "/api/snapshot");
});

test("the shown state is the first that holds: problem, stale, settling, live", async () => {
  const { w } = await started();
  await w.setup();
  await w.snapshot({ captured_at_ms: w.now - STALE_AFTER_MS, settling: true });
  assert.equal(w.view.state, "settling", "exactly the threshold is not stale yet");
  await w.advance(1000);
  await w.snapshot({ captured_at_ms: w.now - STALE_AFTER_MS - 1, settling: true });
  assert.equal(w.view.state, "stale");
  await w.advance(1000);
  await w.snapshot({ captured_at_ms: w.now, settling: false });
  assert.equal(w.view.state, "live");
  await w.advance(1000);
  await w.reply({ status: 503, headers: { "Retry-After": "1" }, body: "starting" });
  assert.equal(w.view.state, "disconnected");
  await w.advance(5000);
  assert.equal(w.view.state, "disconnected", "a held snapshot that went stale does not hide the problem");
});

test("a capped wait shows stale with the snapshot's capture time", async () => {
  const { w } = await started();
  await w.setup();
  const captured = w.now - 4000;
  await w.snapshot({ captured_at_ms: captured, next_ms: 0 });
  assert.equal(w.view.state, "stale");
  assert.equal(w.view.line.snapshot.captured_at_ms, captured);
});

test("starting waits for Retry-After, plus up to 250 ms of jitter", async () => {
  const { w } = await started({ random: 0.99999 });
  await w.reply({ status: 503, headers: { "Retry-After": "1", "Ttam-Run": RUN }, body: "starting" });
  await w.advance(1249);
  assert.equal(w.requests.length, 1);
  await w.advance(1);
  assert.equal(w.requests.length, 2);
  assert.equal(w.last.path, "/api/setup");
});

test("a snapshot's next ask has no jitter", async () => {
  const { w } = await live(400, { random: 0.99999 });
  await w.advance(400);
  assert.equal(w.requests.length, 3);
});

test("show during a pending request leaves one request and one ask timer", async () => {
  const { w, client } = await started();
  await w.setup();
  client.show();
  client.show();
  assert.equal(w.open.length, 1);
  await w.snapshot({ next_ms: 500 });
  client.show();
  assert.equal(w.requests.length, 2);
  assert.equal(w.timers, 2, "the ask timer and the 1 s tick");
  await w.advance(500);
  assert.equal(w.requests.length, 3);
  assert.equal(w.open.length, 1);
});

test("no ask while hidden, and showing asks once", async () => {
  const w = world({ visible: false });
  const client = createClient(w.deps);
  client.start(ACCESS);
  await w.advance(60_000);
  assert.equal(w.requests.length, 0);
  assert.equal(w.timers, 0);
  client.show();
  await flush();
  assert.equal(w.requests.length, 1);
  await w.setup();
  await w.snapshot({ next_ms: 1000 });

  client.hide();
  assert.equal(w.timers, 0);
  await w.advance(60_000);
  assert.equal(w.requests.length, 2);
  client.show();
  await flush();
  assert.equal(w.requests.length, 3);
  assert.equal(w.last.path, "/api/snapshot");

  client.hide();
  assert.equal(w.requests[2]?.ask.signal.aborted, true, "hiding aborts the request");
  await flush();
  assert.equal(w.timers, 0, "the aborted request arms nothing");
  await w.advance(60_000);
  assert.equal(w.requests.length, 3);
});

test("show sends nothing with no token, after a 401 or once stopped", async () => {
  const w = world();
  const client = createClient(w.deps);
  client.start(null);
  assert.equal(w.view.state, "no_token");
  client.hide();
  client.show();
  await w.advance(10_000);
  assert.equal(w.requests.length, 0);
  assert.equal(w.view.state, "no_token");

  for (const [answer, state] of /** @type {const} */ ([
    [{ status: 401, body: "token" }, "no_token"],
    [{ status: 503, headers: { "Ttam-Run": RUN }, body: "shutting_down" }, "stopped"],
  ])) {
    const { w, client } = await live();
    await w.advance(1000);
    await w.reply(answer);
    const asked = w.requests.length;
    client.hide();
    client.show();
    await w.advance(10_000);
    assert.equal(w.requests.length, asked);
    assert.equal(w.view.state, state);
  }
});

test("an answer from before a hide that arrives after the next one does nothing", async () => {
  const { w, client } = await started({ ignoreAbort: true });
  await w.setup();
  const before = w.last;
  client.hide();
  client.show();
  await flush();
  const after = w.last;
  assert.notEqual(before, after);
  await w.snapshot({ generation: 5, next_ms: 1000 }, after);
  await w.snapshot({ generation: 4, next_ms: 10 }, before);
  assert.equal(w.view.line.snapshot.generation, 5);
  await w.advance(999);
  assert.equal(w.requests.length, 3);
  await w.advance(1);
  assert.equal(w.requests.length, 4);
});

test("the tick recomputes staleness from the held snapshot and leaves the connection alone", async () => {
  const { w, client } = await live(1000);
  await w.advance(1000);
  assert.equal(w.open.length, 1, "the next ask hangs");
  const asked = w.requests.length;
  await w.advance(STALE_AFTER_MS - 1000);
  assert.equal(w.view.state, "live");
  await w.advance(1000);
  assert.equal(w.view.state, "stale");
  assert.equal(w.view.now_ms, w.now);
  assert.equal(w.requests.length, asked);

  client.hide();
  const reports = w.views.length;
  await w.advance(10_000);
  assert.equal(w.views.length, reports, "no tick while hidden");

  const { w: failing } = await started();
  await failing.fail();
  await failing.advance(1000);
  assert.equal(failing.view.state, "disconnected");
});

test("a new link restarts from setup in a new epoch", async () => {
  const { w, client } = await live(1000, { ignoreAbort: true });
  await w.advance(1000);
  const old = w.last;
  const held = w.view.line;
  client.start(OTHER_ACCESS);
  await flush();
  assert.equal(w.last.path, "/api/setup");
  assert.equal(w.last.ask.headers.Authorization, `Bearer ${OTHER_TOKEN}`);
  assert.equal(w.view.state, "connecting");
  assert.equal(w.view.line, held);
  const reports = w.views.length;
  await w.snapshot({ generation: 9 }, old);
  assert.equal(w.views.length, reports, "the old epoch's answer does not render");
  await w.setup();
  await w.snapshot({ generation: 1 });
  assert.equal(w.view.state, "live");
  assert.equal(w.view.line.snapshot.generation, 1);
});

test("another run's link drops the snapshot of the run before", async () => {
  const { w, client } = await live(1000);
  assert.notEqual(w.view.line, null);
  client.start(ELSEWHERE);
  assert.equal(w.view.line, null, "no row of the run before shows under the new link");
  assert.equal(w.view.setup, null);
  await flush();
  await w.setup(w.last, SETUP, OTHER_RUN);
  await w.snapshot({ generation: 3, run: OTHER_RUN });
  assert.equal(w.view.line.snapshot.generation, 3);
  client.start(null);
  assert.equal(w.view.line, null, "a malformed link drops it too");
});

test("a new link leaves the stopped and token states", async () => {
  const { w, client } = await started();
  await w.reply({ status: 503, headers: { "Ttam-Run": RUN }, body: "shutting_down" });
  assert.equal(w.view.state, "stopped");
  client.start(OTHER_ACCESS);
  await flush();
  assert.equal(w.last.path, "/api/setup");
  assert.equal(w.view.state, "connecting");
});

test("a render that throws is reported and stops neither the asks nor the tick", async () => {
  const { w, client } = await started();
  w.state.renders_fail = 1;
  await w.setup();
  assert.equal(w.last.path, "/api/snapshot", "after the setup answer");

  w.state.renders_fail = 1;
  await w.snapshot({ next_ms: 500 });
  await w.advance(500);
  assert.equal(w.last.path, "/api/snapshot", "after a snapshot");

  w.state.renders_fail = 1;
  await w.fail();
  await w.advance(2000);
  assert.equal(w.last.path, "/api/snapshot", "after a failure");

  w.state.renders_fail = 1;
  const views = w.views.length;
  await w.advance(2000);
  assert.equal(w.views.length, views + 2, "the tick goes on");

  client.hide();
  w.state.renders_fail = 1;
  client.show();
  await flush();
  assert.equal(w.last.path, "/api/snapshot", "after show");

  w.state.renders_fail = 1;
  client.start(OTHER_ACCESS);
  await flush();
  assert.equal(w.last.path, "/api/setup", "after a new link");
  assert.equal(w.last.ask.headers.Authorization, `Bearer ${OTHER_TOKEN}`);

  assert.equal(w.faults.length, 6);
  assert.ok(w.faults.every((error) => error instanceof Error && error.message === "render failed"));
});

test("a wall clock stepped back does not keep a held snapshot live", async () => {
  const { w } = await live(1000);
  const captured = w.view.line.snapshot.captured_at_ms;
  await w.advance(1000);
  assert.equal(w.open.length, 1, "the next ask hangs");
  w.time.step(-3_600_000);
  await w.advance(STALE_AFTER_MS);
  assert.equal(w.view.state, "stale");
  assert.equal(w.view.now_ms, captured + 1000 + STALE_AFTER_MS, "ages run on from the snapshot");
});

test("a machine that slept while its monotonic clock stood still shows its snapshot stale", async () => {
  const { w } = await live(1000);
  w.time.step(60_000);
  await w.advance(1000);
  assert.equal(w.view.state, "stale");
  assert.equal(w.view.now_ms, w.now);
});

test("a wait the server cannot send is held to the bounds", async () => {
  const { w } = await live(1000);
  await w.advance(1000);
  await w.reply({ status: 200, headers: { "Ttam-Next-Ms": "2147483647", "Ttam-Run": RUN }, body: snapshotBody({ captured_at_ms: w.now }) });
  assert.equal(w.view.state, "live");
  const asked = w.requests.length;
  await w.advance(INTERVAL_MS);
  assert.equal(w.requests.length, asked + 1, "Ttam-Next-Ms at most the interval");

  for (const [after, wait] of /** @type {const} */ ([["0", 1000], ["999999", 10_000]])) {
    await w.reply({ status: 503, headers: { "Retry-After": after, "Ttam-Run": RUN }, body: "starting" });
    const asked = w.requests.length;
    await w.advance(wait - 1);
    assert.equal(w.requests.length, asked, `Retry-After ${after}`);
    await w.advance(1);
    assert.equal(w.requests.length, asked + 1, `Retry-After ${after}`);
  }
});

test("the rows keep the setup of the run they came from", async () => {
  const { w, client } = await live(1000, { ignoreAbort: true });
  const home = w.view.setup.home;
  client.start(OTHER_ACCESS);
  await flush();
  assert.equal(w.view.setup.home, home);
  const other = JSON.stringify({ ...JSON.parse(SETUP), home: "/home/other" });
  await w.setup(w.last, other);
  assert.equal(w.view.setup.home, home, "the old rows with the old run's setup");
  await w.snapshot({ generation: 1 });
  assert.equal(w.view.setup.home, "/home/other");

  const fresh = world();
  const page = createClient(fresh.deps);
  page.start(ACCESS);
  await flush();
  assert.equal(fresh.view.setup, null);
  await fresh.setup(fresh.last, other);
  assert.equal(fresh.view.setup.home, "/home/other", "with no rows, the current run's setup");
});

test("a second tab half an interval later joins the first tab's phase", async () => {
  const time = clock();
  /** @type {number[]} */
  const passes = [];
  /** A server that keeps decision 2: a pass started under 0.9 intervals ago answers at once. */
  const serve = (/** @type {string} */ path) => {
    if (path === "/api/setup") return { headers: { "Ttam-Run": RUN }, body: SETUP };
    const at = time.mono();
    const last = passes.at(-1);
    const joined = last !== undefined && at - last < 0.9 * INTERVAL_MS;
    if (!joined) passes.push(at);
    const start = joined ? last : at;
    return {
      headers: { "Ttam-Next-Ms": String(start + INTERVAL_MS - at), "Ttam-Run": RUN },
      body: snapshotBody({ captured_at_ms: time.wall() }),
    };
  };
  const first = world({ time, serve, random: 0.5 });
  const second = world({ time, serve, random: 0.5 });
  createClient(first.deps).start(ACCESS);
  await flush();
  await time.advance(INTERVAL_MS / 2);
  createClient(second.deps).start(ACCESS);
  await flush();
  await time.advance(10 * INTERVAL_MS);
  assert.equal(passes.length, 11);
  assert.equal(second.view.state, "live");
});

test("an action is the page's POST with the token and a JSON body, sent once", async () => {
  const { w, client } = await acting();
  const under = client.link();
  assert.equal(under, ACCESS);
  const sent = client.act("/api/end/offer", { row_id: "r1" }, ACCESS);
  await flush();
  const request = w.requests.find((r) => r.path === "/api/end/offer");
  assert.ok(request);
  assert.equal(request.ask.method, "POST");
  assert.deepEqual(request.ask.headers, { Authorization: `Bearer ${TOKEN}`, "Content-Type": "application/json" });
  assert.equal(request.ask.body, '{"row_id":"r1"}');
  await w.reply({ headers: { "Ttam-Run": RUN }, body: '{"ok":true}' }, request);
  assert.deepEqual(await sent, { whose: "run", current: true, status: 200, body: '{"ok":true}' });

  const failed = client.act("/api/end/confirm", { ticket: "t" }, ACCESS);
  await flush();
  const confirm = w.requests.filter((r) => r.path === "/api/end/confirm");
  assert.equal(confirm.length, 1);
  await w.fail(confirm[0]);
  assert.deepEqual(await failed, { whose: "unknown", current: true, status: 0, body: null });
  await w.advance(30_000);
  assert.equal(w.requests.filter((r) => r.path === "/api/end/confirm").length, 1, "never sent again");
});

test("an action's answer is the run's only by its mark, and its body is read only then", async () => {
  const { w, client } = await acting();
  for (const [headers, whose] of /** @type {const} */ ([
    [{}, "unknown"],
    [{ "Ttam-Run": OTHER_RUN }, "other"],
  ])) {
    const sent = client.act("/api/end/offer", {}, ACCESS);
    await flush();
    const request = w.requests.filter((r) => r.path === "/api/end/offer").at(-1);
    await w.reply({ headers, body: '{"ok":true}' }, request);
    // Another program's mark ends the link the action went under.
    assert.deepEqual(await sent, { whose, current: whose === "unknown", status: 200, body: null });
  }
});

test("an action goes only under the link the tab has, and says when the link changed", async () => {
  const { w, client } = await acting();
  const before = w.requests.length;
  assert.deepEqual(await client.act("/api/end/confirm", {}, OTHER_ACCESS), { whose: "unknown", current: false, status: 0, body: null });
  assert.equal(w.requests.length, before, "nothing sent");
  const sent = client.act("/api/end/confirm", {}, ACCESS);
  await flush();
  const request = w.requests.find((r) => r.path === "/api/end/confirm");
  client.start(ELSEWHERE);
  await w.reply({ headers: { "Ttam-Run": RUN }, body: "{}" }, request);
  assert.equal((await sent).current, false);
  assert.equal(client.link(), ELSEWHERE);
});

/** A live client, whose page can end sessions. @param {Parameters<typeof world>[0]} [options] */
async function acting(options) {
  const { w, client } = await live(1000, options);
  assert.equal(w.view.actions, true);
  return { w, client };
}

/** How many actions the page has sent. @param {ReturnType<typeof import("./fakes.js").world>} w */
const actions = (w) => w.requests.filter((r) => r.path.startsWith("/api/end/")).length;

test("an action goes only while the link's own setup has come", async () => {
  const { w: before, client: early } = await started();
  assert.equal(before.view.actions, false);
  assert.deepEqual(await early.act("/api/end/offer", {}, ACCESS), { whose: "unknown", current: false, status: 0, body: null });
  assert.equal(actions(before), 0, "no setup yet");

  const { w: other, client: moved } = await acting();
  moved.start(OTHER_ACCESS);
  await flush();
  assert.equal(other.view.actions, false, "a new link has no setup yet");
  assert.deepEqual(await moved.act("/api/end/offer", {}, OTHER_ACCESS), { whose: "unknown", current: false, status: 0, body: null });
  assert.equal(actions(other), 0, "the setup of the link before does not count");
});

test("a link that a poll ends leaves nothing usable: no opener, no action, no poll", async () => {
  for (const [name, reply] of /** @type {const} */ ([
    ["401", { status: 401, body: "token" }],
    ["another mark", { status: 200, headers: { "Ttam-Next-Ms": "500", "Ttam-Run": OTHER_RUN }, body: "{}" }],
  ])) {
    const { w, client } = await acting();
    await w.advance(1000);
    await w.reply(reply);
    assert.equal(w.view.state, "no_token", name);
    assert.equal(w.view.actions, false, `${name}: no opener`);
    assert.equal(client.link(), null, name);
    assert.equal(w.state.forgotten, 1, name);
    const asked = w.requests.length;
    assert.deepEqual(await client.act("/api/end/offer", {}, ACCESS), { whose: "unknown", current: false, status: 0, body: null });
    client.hide();
    client.show();
    await w.advance(60_000);
    assert.equal(w.requests.length, asked, `${name}: nothing sent again`);
  }
});

test("an action's answer that ends the link ends the polls too, and an answer under way does nothing", async () => {
  for (const [name, reply] of /** @type {const} */ ([
    ["401", { status: 401, body: "token" }],
    ["another mark", { headers: { "Ttam-Run": OTHER_RUN }, body: "{}" }],
  ])) {
    // The server answers a poll that the page ended: that answer must show nothing.
    const { w, client } = await acting({ ignoreAbort: true });
    await w.advance(1000);
    const poll = w.last;
    assert.equal(poll.path, "/api/snapshot");
    const sent = client.act("/api/end/offer", {}, ACCESS);
    await flush();
    const offer = w.requests.find((r) => r.path === "/api/end/offer");
    assert.ok(offer);
    await w.reply(reply, offer);
    assert.equal((await sent).current, false, name);
    assert.equal(w.view.state, "no_token", name);
    assert.equal(w.view.actions, false, name);
    assert.equal(client.link(), null, name);
    assert.equal(w.state.forgotten, 1, name);
    assert.equal(poll.ask.signal.aborted, true, `${name}: the poll under way is ended`);
    const reports = w.views.length;
    assert.equal(poll.done, false, `${name}: the poll's answer is still to come`);
    await w.snapshot({ generation: 9 }, poll);
    assert.equal(w.views.length, reports, `${name}: its answer shows nothing`);
    const asked = w.requests.length;
    client.hide();
    client.show();
    await w.advance(60_000);
    assert.equal(w.requests.length, asked, `${name}: nothing sent again`);
  }
});

test("an action's answer that ends the link ends it also after the same link came again", async () => {
  for (const [name, reply] of /** @type {const} */ ([
    ["401", { status: 401, body: "token" }],
    ["another mark", { headers: { "Ttam-Run": OTHER_RUN }, body: "{}" }],
  ])) {
    const { w, client } = await acting();
    const sent = client.act("/api/end/confirm", {}, ACCESS);
    await flush();
    const confirm = w.requests.find((r) => r.path === "/api/end/confirm");
    assert.ok(confirm);
    client.start({ ...ACCESS });
    await flush();
    const setup = w.last;
    assert.equal(setup.path, "/api/setup", name);
    await w.reply(reply, confirm);
    assert.equal((await sent).current, false, `${name}: the answer is not taken under the link that came again`);
    assert.equal(w.view.state, "no_token", name);
    assert.equal(client.link(), null, name);
    assert.equal(w.state.forgotten, 1, name);
    assert.equal(setup.ask.signal.aborted, true, `${name}: the poll under way is ended`);
    const asked = w.requests.length;
    client.hide();
    client.show();
    await w.advance(60_000);
    assert.equal(w.requests.length, asked, `${name}: nothing sent again`);
  }
});

test("an action's success under the link before is not current once the same link came again", async () => {
  const { w, client } = await acting();
  const sent = client.act("/api/end/confirm", {}, ACCESS);
  await flush();
  const confirm = w.requests.find((r) => r.path === "/api/end/confirm");
  assert.ok(confirm);
  const again = { ...ACCESS };
  client.start(again);
  await flush();
  await w.reply({ headers: { "Ttam-Run": RUN }, body: "{}" }, confirm);
  const answer = await sent;
  assert.equal(answer.whose, "run");
  assert.equal(answer.current, false, "taken by the link object, not its value");
  assert.equal(client.link(), again, "the link that came again stays");
  assert.equal(w.state.forgotten, 0);
});

test("what the run's pass waits for comes with the answers to snapshot requests, and goes with the first that does not say it", async () => {
  const { w } = await started();
  await w.setup();
  const waiting = { subject: "codex:späre", since_ms: w.now - 12_000 };
  // Escaped as the server writes it: a header value holds only ASCII.
  const header = JSON.stringify(waiting).replace(/[^\x00-\x7f]/g, (c) => `\\u${c.charCodeAt(0).toString(16).padStart(4, "0")}`);
  await w.reply({ status: 503, headers: { "Retry-After": "1", "Ttam-Run": RUN, "Ttam-Waiting": header }, body: "starting" });
  assert.equal(w.view.state, "connecting");
  assert.deepEqual(w.view.waiting, waiting, "before the first snapshot");
  await w.advance(1000);
  await w.reply({
    headers: { "Ttam-Next-Ms": "1000", "Ttam-Run": RUN, "Ttam-Waiting": header },
    body: snapshotBody({ captured_at_ms: w.now - 9000 }),
  });
  assert.deepEqual(w.view.waiting, waiting, "beside a snapshot");
  await w.advance(1000);
  await w.snapshot();
  assert.equal(w.view.waiting, null);
});

test("a page faster than the server's wait for a pass that stands still waits as the server says", async () => {
  const { w } = await started();
  const fast = JSON.parse(SETUP);
  fast.interval_ms = 250;
  await w.setup(w.last, JSON.stringify(fast));
  const header = JSON.stringify({ subject: "a step after codex:spare", since_ms: w.now - 6000 });
  await w.reply({ headers: { "Ttam-Next-Ms": "1000", "Ttam-Run": RUN, "Ttam-Waiting": header }, body: snapshotBody({ captured_at_ms: w.now - 6000 }) });
  assert.equal(w.view.waiting?.subject, "a step after codex:spare");
  const asked = w.requests.length;
  await w.advance(999);
  assert.equal(w.requests.length, asked, "not at the page's own interval");
  await w.advance(1);
  assert.equal(w.requests.length, asked + 1);
  // Without a stall, the page's interval bounds the wait again.
  await w.reply({ headers: { "Ttam-Next-Ms": "1000", "Ttam-Run": RUN }, body: snapshotBody({ captured_at_ms: w.now }) });
  await w.advance(250);
  assert.equal(w.requests.length, asked + 2);
});

test("a Ttam-Waiting the page cannot read makes the answer unreadable", async () => {
  const { w } = await started();
  await w.setup();
  for (const header of ["not json", JSON.stringify({ subject: "codex:spare" }), JSON.stringify({ subject: 7, since_ms: 1 })]) {
    await w.reply({ headers: { "Ttam-Next-Ms": "1000", "Ttam-Run": RUN, "Ttam-Waiting": header }, body: snapshotBody({ captured_at_ms: w.now }) });
    assert.equal(w.view.state, "unreadable", header);
    assert.equal(w.view.waiting, null, header);
    await w.advance(2000);
  }
});

test("what a run's pass waits for goes with the run: under another run's link, without a link, and with a link that is no good", async () => {
  const waitingHeader = () => JSON.stringify({ subject: "codex:spare", since_ms: 1 });
  /** A client whose run's pass waits, as the last answer said. */
  async function waiting() {
    const { w, client } = await live(1000);
    await w.advance(1000);
    await w.reply({ headers: { "Ttam-Next-Ms": "1000", "Ttam-Run": RUN, "Ttam-Waiting": waitingHeader() }, body: snapshotBody({ captured_at_ms: w.now }) });
    assert.deepEqual(w.view.waiting, { subject: "codex:spare", since_ms: 1 });
    return { w, client };
  }
  {
    const { w, client } = await waiting();
    client.start(ELSEWHERE);
    assert.equal(w.view.waiting, null, "another run");
  }
  {
    const { w, client } = await waiting();
    client.start(null);
    assert.equal(w.view.waiting, null, "no link");
  }
  {
    const { w } = await waiting();
    await w.advance(1000);
    await w.reply({ status: 401, body: "" });
    assert.equal(w.view.state, "no_token");
    assert.equal(w.view.waiting, null, "a link that is no good");
  }
  {
    // The same run's link again keeps what it knows of the run.
    const { w, client } = await waiting();
    client.start(OTHER_ACCESS);
    assert.deepEqual(w.view.waiting, { subject: "codex:spare", since_ms: 1 }, "the same run");
  }
});
