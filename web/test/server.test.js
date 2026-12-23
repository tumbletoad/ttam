// The page's modules against a real `ttam --demo -i 1 web`: the binary that
// TTAM_WEB_BIN names, which `cargo test --test web_page` sets to its own
// build. Real fetch, real timers; the window around them is a stand-in.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createServer } from "node:http";
import { describe, test } from "node:test";
import { startPage } from "../page.js";
import { SETUP, sha256 } from "./fakes.js";

const BIN = process.env["TTAM_WEB_BIN"];
const skip = BIN === undefined ? "TTAM_WEB_BIN names no ttam binary; cargo test --test web_page sets it where ttam web runs" : false;
const INTERVAL_MS = 1000;
/** Generous: other test suites may share the machine. */
const WAIT_MS = 20_000;

/** @typedef {import("node:test").TestContext} TestContext */

/**
 * A `ttam web` of its own, once it has printed its link. The link holds the
 * run's token and the fingerprint of its mark, so no failure quotes it.
 * `ended` settles once the process and its output have closed.
 * @param {TestContext} t
 * @returns {Promise<{ origin: string, token: string, fingerprint: string, end: () => void, ended: Promise<void> }>}
 */
function startWeb(t) {
  const child = spawn(/** @type {string} */ (BIN), ["--demo", "-i", String(INTERVAL_MS / 1000), "web"], {
    stdio: ["ignore", "pipe", "ignore"],
  });
  const end = () => {
    if (!child.killed && child.exitCode === null && child.signalCode === null) child.kill();
  };
  /** @type {Promise<void>} */
  const ended = new Promise((resolve) => child.once("close", () => resolve()));
  t.after(async () => {
    end();
    await ended;
  });
  return new Promise((resolve, reject) => {
    let out = "";
    const timer = setTimeout(() => reject(new Error("ttam web printed no link in time")), WAIT_MS);
    child.on("error", (error) => {
      clearTimeout(timer);
      reject(new Error(`ttam web did not start: ${error.message}`));
    });
    child.once("close", () => {
      clearTimeout(timer);
      if (!out.includes("\n")) reject(new Error("ttam web exited before printing its link"));
    });
    child.stdout.setEncoding("utf8");
    child.stdout.on("data", (chunk) => {
      out += chunk;
      const first = out.split("\n", 1)[0];
      if (first === undefined || !out.includes("\n")) return;
      clearTimeout(timer);
      const link = /^TTAM web: (http:\/\/127\.0\.0\.1:[0-9]+)\/#token=([0-9a-f]{64})&run=([0-9a-f]{64})\r?$/.exec(first);
      if (link === null) reject(new Error("ttam web's first line is not a link to 127.0.0.1 with a token and a fingerprint"));
      else {
        const [origin = "", token = "", fingerprint = ""] = link.slice(1);
        resolve({ origin, token, fingerprint, end, ended });
      }
    });
  });
}

/**
 * A tab on `origin` opened at `hash`, with its own storage unless given one.
 * @param {TestContext} t
 * @param {string} origin
 * @param {string} hash
 * @param {Map<string, string>} [items]
 */
function tab(t, origin, hash, items = new Map()) {
  /** @type {any[]} */
  const views = [];
  /** @type {string[]} */
  const asked = [];
  /** @type {unknown[]} */
  const faults = [];
  /** @type {Map<string, () => void>} */
  const listeners = new Map();
  const document = {
    visibilityState: "visible",
    addEventListener: (/** @type {string} */ type, /** @type {() => void} */ run) => listeners.set(type, run),
  };
  const location = { hash, pathname: "/", search: "" };
  const window = {
    location,
    history: {
      state: null,
      replaceState: () => void (location.hash = ""),
    },
    sessionStorage: {
      getItem: (/** @type {string} */ key) => items.get(key) ?? null,
      setItem: (/** @type {string} */ key, /** @type {string} */ value) => void items.set(key, value),
      removeItem: (/** @type {string} */ key) => void items.delete(key),
    },
    document,
    addEventListener: () => {},
    fetch: (/** @type {string} */ path, /** @type {RequestInit} */ ask) => {
      asked.push(path);
      return fetch(new URL(path, origin), ask);
    },
    setTimeout: (/** @type {() => void} */ run, /** @type {number} */ ms) => setTimeout(run, ms),
    clearTimeout: (/** @type {any} */ id) => clearTimeout(id),
    performance,
    reportError: (/** @type {unknown} */ error) => void faults.push(error),
    crypto: globalThis.crypto,
  };
  /** @param {"visible" | "hidden"} state */
  const turn = (state) => {
    document.visibilityState = state;
    listeners.get("visibilitychange")?.();
  };
  const client = startPage(/** @type {any} */ (window), (view) => views.push(view));
  // Stop timers even if the visibility listener under test failed.
  t.after(() => client.hide());
  return {
    views,
    asked,
    faults,
    items,
    turn,
    get view() {
      return views.at(-1);
    },
    /** The generation of each snapshot the tab was shown, in order, once each. */
    get generations() {
      /** @type {number[]} */
      const seen = [];
      for (const view of views) {
        const generation = view.line?.snapshot.generation;
        if (generation !== undefined && seen.at(-1) !== generation) seen.push(generation);
      }
      return seen;
    },
  };
}

/**
 * @param {() => boolean} done
 * @param {string} what
 * @param {number} [within]
 */
async function until(done, what, within = WAIT_MS) {
  const began = performance.now();
  while (!done()) {
    if (performance.now() - began > within) assert.fail(`${what} within ${within} ms`);
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
}

const sleep = (/** @type {number} */ ms) => new Promise((resolve) => setTimeout(resolve, ms));

/** The fragment of the printed link. @param {{ token: string, fingerprint: string }} web */
const linkOf = (web) => `#token=${web.token}&run=${web.fingerprint}`;

/**
 * A GET of `path` as the page sends it, with `token` or none.
 * @param {string} origin @param {string} path @param {string | null} token
 */
async function get(origin, path, token) {
  const answer = await fetch(new URL(path, origin), {
    headers: token === null ? {} : { Authorization: `Bearer ${token}` },
  });
  const headers = [...answer.headers].map(([name, value]) => `${name}: ${value}`).join("\n");
  return { status: answer.status, mark: answer.headers.get("Ttam-Run"), text: `${headers}\n\n${await answer.text()}` };
}

test("the link carries the SHA-256 of the mark, which the run sends only with its token", { skip }, async (t) => {
  const web = await startWeb(t);
  const setup = await get(web.origin, "/api/setup", web.token);
  assert.equal(setup.status, 200);
  const mark = setup.mark ?? "";
  assert.match(mark, /^[0-9a-f]{64}$/);
  assert.equal(sha256(mark), web.fingerprint, "the link's fingerprint is the hash of the run's mark");
  assert.notEqual(mark, web.fingerprint, "the link holds no mark");
  assert.notEqual(mark, web.token);
  const snapshot = await get(web.origin, "/api/snapshot", web.token);
  assert.equal(snapshot.mark, mark, "one mark for the whole run");
  // Every answer to a request without the token, and every file.
  const unauthenticated = [
    await get(web.origin, "/api/setup", null),
    await get(web.origin, "/api/snapshot", null),
    await get(web.origin, "/api/setup", "0".repeat(64)),
    await get(web.origin, "/", null),
    await get(web.origin, "/app.js", null),
  ];
  for (const answer of unauthenticated) assert.ok(!answer.text.includes(mark), `the mark is in an answer of status ${answer.status}`);
});

test("the link alone does not let another program on the run's port pass as the run", { skip }, async (t) => {
  const web = await startWeb(t);
  const { port } = new URL(web.origin);
  web.end();
  await web.ended;
  // A program that has the printed link, and so the token and the
  // fingerprint, takes the port and answers as the run would, with the best
  // mark it has.
  /** @type {string[]} */
  const received = [];
  const standIn = createServer((request, response) => {
    received.push(`${request.url} ${request.headers.authorization}`);
    const snapshot = request.url === "/api/snapshot";
    response.writeHead(200, { "Content-Type": "application/json", "Ttam-Run": web.fingerprint, ...(snapshot ? { "Ttam-Next-Ms": "500" } : {}) });
    response.end(snapshot ? "{}" : SETUP);
  });
  await new Promise((resolve, reject) => {
    standIn.once("error", reject);
    standIn.listen(Number(port), "127.0.0.1", () => resolve(undefined));
  });
  t.after(() => new Promise((resolve, reject) => {
    standIn.close((error) => error ? reject(error) : resolve(undefined));
  }));
  const page = tab(t, web.origin, linkOf(web));
  await until(() => page.view?.state === "no_token", "the token state");
  await sleep(3 * INTERVAL_MS);
  assert.deepEqual(received, [`/api/setup Bearer ${web.token}`], "the token goes to it once");
  assert.ok(page.views.every((view) => view.line === null && view.setup === null), "nothing of it shows");
  assert.equal(page.items.size, 0, "the link is forgotten");
});

// Overlap only waits on separate, running servers. Keep both the port
// reuse above and the check for a disconnected server below exclusive.
describe("independent demo servers", { concurrency: 4 }, () => {
  test("a page with the printed link goes live on the demo and asks once per pass", { skip }, async (t) => {
    const web = await startWeb(t);
    const page = tab(t, web.origin, linkOf(web));
    await until(() => page.view?.state === "live", "live");
    assert.equal(page.view.setup.demo, true);
    assert.ok(page.view.line.snapshot.agents.length > 0);
    assert.equal(page.asked[0], "/api/setup");
    const first = page.asked.length;
    await sleep(4.5 * INTERVAL_MS);
    const snapshots = page.asked.length - first;
    assert.ok(snapshots >= 3 && snapshots <= 6, `${snapshots} snapshots in 4.5 intervals`);
    const generations = page.generations;
    for (const [index, generation] of generations.entries()) {
      if (index > 0) assert.ok(generation > (generations[index - 1] ?? Infinity), `${generations}`);
    }
    assert.ok(generations.length >= snapshots, `each ask its own pass: ${generations}, ${snapshots} asks`);
    assert.deepEqual(page.faults, []);
  });

  test("a second page joins the first one's phase and they share passes", { skip }, async (t) => {
    const web = await startWeb(t);
    const one = tab(t, web.origin, linkOf(web));
    await until(() => one.view?.state === "live", "the first page live");
    await sleep(INTERVAL_MS / 2);
    const two = tab(t, web.origin, linkOf(web));
    await until(() => two.view?.state === "live", "the second page live");
    const from = Math.max(...one.generations, ...two.generations);
    await sleep(5 * INTERVAL_MS);
    const later = (/** @type {number[]} */ seen) => seen.filter((generation) => generation > from);
    const passes = new Set([...later(one.generations), ...later(two.generations)]).size;
    const asks = Math.max(later(one.generations).length, later(two.generations).length);
    assert.ok(passes <= asks + 1, `${passes} passes for ${asks} asks of each page`);
  });

  test("a hidden page asks nothing, and shown again it is live", { skip }, async (t) => {
    const web = await startWeb(t);
    const page = tab(t, web.origin, linkOf(web));
    await until(() => page.view?.state === "live", "live");
    page.turn("hidden");
    const asked = page.asked.length;
    await sleep(3 * INTERVAL_MS);
    assert.equal(page.asked.length, asked);
    page.turn("visible");
    const shown = page.views.length;
    await until(() => page.views.length > shown && page.view.state === "live" && page.asked.length > asked, "live again");
  });

  test("a link with the run's token and another run's fingerprint never shows data and asks once", { skip }, async (t) => {
    const web = await startWeb(t);
    const page = tab(t, web.origin, `#token=${web.token}&run=${"5".repeat(64)}`);
    await until(() => page.view?.state === "no_token", "the token state");
    await sleep(3 * INTERVAL_MS);
    assert.deepEqual(page.asked, ["/api/setup"]);
    assert.ok(page.views.every((view) => view.line === null && view.setup === null));
    const right = tab(t, web.origin, linkOf(web));
    await until(() => right.view?.state === "live", "live with the printed link");
  });
});

test("a page with another run's token shows the token state and forgets it", { skip }, async (t) => {
  const web = await startWeb(t);
  const page = tab(t, web.origin, `#token=${"0".repeat(64)}&run=${web.fingerprint}`);
  await until(() => page.view?.state === "no_token", "the token state");
  assert.deepEqual(page.asked, ["/api/setup"]);
  assert.equal(page.items.size, 0);
});

test("a page whose ttam web ends shows it disconnected", { skip }, async (t) => {
  const web = await startWeb(t);
  const page = tab(t, web.origin, linkOf(web));
  await until(() => page.view?.state === "live", "live");
  web.end();
  await until(() => page.view.state === "disconnected" || page.view.state === "stopped", "disconnected", 3000);
  assert.ok(page.view.line !== null, "the last rows stay");
});
