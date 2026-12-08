// A hand-driven world for the client: a clock, timers that fire only when a
// test advances the clock, and requests that a test answers.
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";

export const ROOT = join(dirname(fileURLToPath(import.meta.url)), "..", "..");
/** A committed file, by its path from the repository's root. */
export const fixture = (/** @type {string} */ path) => readFileSync(join(ROOT, path), "utf8");

export const TOKEN = "a".repeat(64);
export const OTHER_TOKEN = "0123456789abcdef".repeat(4);
export const START_MS = 1_794_385_800_000;

export const SETUP = fixture("crates/ttam/tests/fixtures/web/setup-demo.json");
/** The SHA-256 of `text`, in hex, as node computes it apart from the page. @param {string} text */
export const sha256 = (text) => createHash("sha256").update(text).digest("hex");
/** The mark that every answer of SETUP's run carries. */
export const RUN = "fedcba9876543210".repeat(4);
/** The fingerprint of RUN that its printed link carries. */
export const FINGERPRINT = sha256(RUN);
/** A mark no run of the tests has. */
export const OTHER_RUN = "5".repeat(64);
/** What the printed link of SETUP's run gives a tab. */
export const ACCESS = { token: TOKEN, fingerprint: FINGERPRINT };
/** Another link to the same run, with another token. */
export const OTHER_ACCESS = { token: OTHER_TOKEN, fingerprint: FINGERPRINT };
/** The link of another run. */
export const ELSEWHERE = { token: OTHER_TOKEN, fingerprint: sha256(OTHER_RUN) };
/** The fragment of ACCESS's link. */
export const LINK = `#token=${TOKEN}&run=${FINGERPRINT}`;
/** @type {any} */
const DEMO = JSON.parse(fixture("tests/fixtures/json/snapshot-demo.json"));

/**
 * A snapshot answer's body.
 * @param {{ captured_at_ms: number, generation?: number, settling?: boolean }} at
 */
export function snapshotBody({ captured_at_ms, generation = 1, settling = false }) {
  return JSON.stringify({
    id: null,
    type: "snapshot",
    settling,
    usage: "live",
    snapshot: { ...DEMO, captured_at_ms, generation },
  });
}

/** @param {Record<string, string>} headers */
function headerMap(headers) {
  const lower = new Map(Object.entries(headers).map(([k, v]) => [k.toLowerCase(), v]));
  return { get: (/** @type {string} */ name) => lower.get(name.toLowerCase()) ?? null };
}

export const flush = () => new Promise((resolve) => setImmediate(resolve));

/**
 * Time for one or more tabs: a monotonic clock that timers follow, and a wall
 * clock that a test can step apart from it, as a clock change or a suspended
 * machine does.
 */
export function clock() {
  let mono = 0;
  let offset = START_MS;
  let nextId = 1;
  /** @type {Map<number, { at: number, run: () => void }>} */
  const timers = new Map();
  return {
    timers,
    wall: () => mono + offset,
    mono: () => mono,
    /** @param {() => void} run @param {number} ms */
    setTimer(run, ms) {
      const id = nextId++;
      timers.set(id, { at: mono + ms, run });
      return id;
    },
    /** @param {number} id */
    clearTimer(id) {
      timers.delete(id);
    },
    /** Moves the wall clock alone. @param {number} ms */
    step(ms) {
      offset += ms;
    },
    /** Moves both clocks, firing each timer that falls due in order. @param {number} ms */
    async advance(ms) {
      const until = mono + ms;
      for (;;) {
        const due = [...timers.entries()].filter(([, t]) => t.at <= until).sort((a, b) => a[1].at - b[1].at || a[0] - b[0]);
        const first = due[0];
        if (first === undefined) break;
        const [id, timer] = first;
        timers.delete(id);
        mono = timer.at;
        timer.run();
        await flush();
      }
      mono = until;
    },
  };
}

/**
 * An answer a test gives.
 * @typedef {{ status?: number, headers?: Record<string, string>, body?: string | ReadableStream<Uint8Array> }} Reply
 */

/**
 * @param {{ visible?: boolean, random?: number, ignoreAbort?: boolean, time?: ReturnType<typeof clock>, serve?: (path: string) => Reply }} [options]
 * `serve` answers every request at once; without it a test answers each one.
 */
export function world({ visible = true, random = 0, ignoreAbort = false, time = clock(), serve } = {}) {
  /** @type {{ path: string, ask: any, resolve: (a: any) => void, reject: (e: unknown) => void, done: boolean }[]} */
  const requests = [];
  /** @type {any[]} */
  const views = [];
  /** @type {unknown[]} */
  const faults = [];
  /** `renders_fail`: how many of the next renders throw; `forgotten`: how often the token was. */
  const state = { visible, random, renders_fail: 0, forgotten: 0 };

  const deps = {
    fetch(/** @type {string} */ path, /** @type {any} */ ask) {
      // What every request the page sends must carry.
      assert.equal(ask.credentials, "omit");
      assert.equal(ask.cache, "no-store");
      assert.equal(ask.referrerPolicy, "no-referrer");
      // Only an action posts, a JSON body, and never follows a redirect.
      if (path.startsWith("/api/end/")) {
        assert.equal(ask.method, "POST");
        assert.equal(ask.headers["Content-Type"], "application/json");
        assert.equal(typeof ask.body, "string");
      } else assert.equal(ask.method, "GET");
      assert.equal(ask.redirect, "manual");
      assert.match(ask.headers.Authorization, /^Bearer [0-9a-f]{64}$/);
      return new Promise((resolve, reject) => {
        const request = { path, ask, resolve, reject, done: false };
        requests.push(request);
        if (serve !== undefined) {
          request.done = true;
          resolve(answer(serve(path)));
        } else if (!ignoreAbort) {
          ask.signal.addEventListener("abort", () => {
            request.done = true;
            reject(new DOMException("aborted", "AbortError"));
          });
        }
      });
    },
    setTimer: time.setTimer,
    clearTimer: time.clearTimer,
    now: time.wall,
    monotonic: time.mono,
    random: () => state.random,
    visible: () => state.visible,
    report(/** @type {any} */ view) {
      views.push(view);
      if (state.renders_fail > 0) {
        state.renders_fail -= 1;
        throw new Error("render failed");
      }
    },
    fault: (/** @type {unknown} */ error) => void faults.push(error),
    forget() {
      state.forgotten += 1;
    },
    digest: async (/** @type {string} */ text) => sha256(text),
  };

  return {
    deps,
    requests,
    views,
    faults,
    state,
    time,
    get now() {
      return time.wall();
    },
    /** The newest view. */
    get view() {
      return views.at(-1);
    },
    /** Requests not yet answered or aborted. */
    get open() {
      return requests.filter((r) => !r.done);
    },
    /** Armed timers, the 1 s tick included. */
    get timers() {
      return time.timers.size;
    },
    /** The newest request, which must still be open. */
    get last() {
      const request = requests.at(-1);
      assert.ok(request && !request.done, "an open request");
      return request;
    },
    /**
     * Answers a request.
     * @param {Reply} reply
     */
    async reply(reply, request = this.last) {
      request.done = true;
      request.resolve(answer(reply));
      await flush();
    },
    async fail(request = this.last) {
      request.done = true;
      request.reject(new TypeError("Failed to fetch"));
      await flush();
    },
    async setup(request = this.last, body = SETUP, run = RUN) {
      assert.equal(request.path, "/api/setup");
      await this.reply({ headers: { "Ttam-Run": run }, body }, request);
    },
    /**
     * @param {{ next_ms?: number, captured_at_ms?: number, generation?: number, settling?: boolean, run?: string }} [line]
     */
    async snapshot({ next_ms = 1000, captured_at_ms = time.wall(), generation = 1, settling = false, run = RUN } = {}, request = this.last) {
      assert.equal(request.path, "/api/snapshot");
      await this.reply(
        { headers: { "Ttam-Next-Ms": String(next_ms), "Ttam-Run": run }, body: snapshotBody({ captured_at_ms, generation, settling }) },
        request,
      );
    },
    /** @param {number} ms */
    advance: (ms) => time.advance(ms),
  };
}

/** A body held in memory, read in microtasks alone, so one `flush` drains it on every Node. @param {string} text */
function bodyOf(text) {
  const bytes = new TextEncoder().encode(text);
  return new ReadableStream({
    start(controller) {
      if (bytes.length > 0) controller.enqueue(bytes);
      controller.close();
    },
  });
}

/** @param {Reply} reply */
function answer({ status = 200, headers = {}, body = "" }) {
  return { status, headers: headerMap(headers), body: typeof body === "string" ? bodyOf(body) : body };
}
