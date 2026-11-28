import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { test } from "node:test";
import { startPage } from "../page.js";
import { FINGERPRINT, LINK, OTHER_RUN, OTHER_TOKEN, SETUP, TOKEN, flush, world } from "./fakes.js";

/**
 * A window that records the order of address changes and requests.
 * @param {string} hash
 * @param {{ storage?: "works" | "throws", items?: Map<string, string> }} [options]
 * `items` is the tab's storage, which a reload keeps.
 */
function browser(hash, { storage = "works", items = new Map() } = {}) {
  const w = world();
  /** @type {string[]} */
  const log = [];
  /** @type {unknown[]} */
  const reported = [];
  /** @type {Map<string, () => void>} */
  const listeners = new Map();
  const document = {
    visibilityState: "visible",
    addEventListener: (/** @type {string} */ type, /** @type {() => void} */ run) => listeners.set(`document:${type}`, run),
  };
  const location = { hash, pathname: "/", search: "" };
  const window = {
    location,
    history: {
      state: null,
      replaceState(/** @type {unknown} */ _data, /** @type {string} */ _unused, /** @type {string} */ url) {
        log.push(`address ${url}`);
        location.hash = "";
      },
    },
    get sessionStorage() {
      if (storage === "throws") throw new DOMException("site data is blocked", "SecurityError");
      return {
        getItem: (/** @type {string} */ key) => items.get(key) ?? null,
        setItem: (/** @type {string} */ key, /** @type {string} */ value) => void items.set(key, value),
        removeItem: (/** @type {string} */ key) => void items.delete(key),
      };
    },
    document,
    addEventListener: (/** @type {string} */ type, /** @type {() => void} */ run) => listeners.set(`window:${type}`, run),
    fetch(/** @type {string} */ path, /** @type {any} */ ask) {
      log.push(`fetch ${path} ${ask.headers.Authorization}`);
      return w.deps.fetch(path, ask);
    },
    setTimeout: w.deps.setTimer,
    clearTimeout: w.deps.clearTimer,
    performance: { now: w.deps.monotonic },
    reportError: (/** @type {unknown} */ error) => void reported.push(error),
    // Node's WebCrypto answers on a thread of its own, at times after a
    // test's flush; token.test.js checks that both give the same digest.
    crypto: { subtle: { digest: async (/** @type {string} */ _algorithm, /** @type {Uint8Array} */ data) => createHash("sha256").update(data).digest() } },
  };
  /** @param {string} name */
  const fire = (name) => {
    const run = listeners.get(name);
    assert.ok(run, name);
    run();
  };
  return { w, log, reported, items, window, document, location, fire };
}

test("with storage that throws, the link works and loses its fragment before any request", async () => {
  const page = browser(LINK, { storage: "throws" });
  startPage(/** @type {any} */ (page.window), () => {});
  await flush();
  assert.deepEqual(page.log, ["address /", `fetch /api/setup Bearer ${TOKEN}`]);
  assert.equal(page.location.hash, "");
});

test("a page opened without a link sends nothing", async () => {
  const page = browser("");
  /** @type {any[]} */
  const views = [];
  startPage(/** @type {any} */ (page.window), (view) => views.push(view));
  await page.w.advance(10_000);
  assert.deepEqual(page.log, []);
  assert.equal(views.at(-1)?.state, "no_token");
});

test("a pasted link restarts from setup; another fragment does nothing", async () => {
  const page = browser(LINK);
  startPage(/** @type {any} */ (page.window), () => {});
  await flush();
  await page.w.setup();
  page.location.hash = "#elsewhere";
  page.fire("window:hashchange");
  await flush();
  page.location.hash = `#token=${OTHER_TOKEN}&run=${FINGERPRINT}`;
  page.fire("window:hashchange");
  await flush();
  assert.deepEqual(page.log, [
    "address /",
    `fetch /api/setup Bearer ${TOKEN}`,
    `fetch /api/snapshot Bearer ${TOKEN}`,
    "address /",
    `fetch /api/setup Bearer ${OTHER_TOKEN}`,
  ]);
});

test("a hidden tab stops asking and a shown one asks again", async () => {
  const page = browser(LINK);
  startPage(/** @type {any} */ (page.window), () => {});
  await flush();
  page.document.visibilityState = "hidden";
  page.fire("document:visibilitychange");
  await page.w.advance(60_000);
  assert.equal(page.log.length, 2);
  page.document.visibilityState = "visible";
  page.fire("document:visibilitychange");
  await flush();
  assert.deepEqual(page.log.slice(2), [`fetch /api/setup Bearer ${TOKEN}`]);
});

test("a refused token is forgotten, so a reload sends nothing", async () => {
  const page = browser(LINK);
  startPage(/** @type {any} */ (page.window), () => {});
  await flush();
  await page.w.reply({ status: 401, headers: { "WWW-Authenticate": "Bearer" }, body: "token" });

  const reload = browser("", { items: page.items });
  /** @type {any[]} */
  const views = [];
  startPage(/** @type {any} */ (reload.window), (view) => views.push(view));
  await reload.w.advance(10_000);
  assert.deepEqual(reload.log, []);
  assert.equal(views.at(-1)?.state, "no_token");
});

test("a render that throws reaches the console and the page goes on asking", async () => {
  const page = browser(LINK);
  let fail = true;
  startPage(/** @type {any} */ (page.window), () => {
    if (fail) throw new Error("render failed");
  });
  await flush();
  fail = false;
  await page.w.setup();
  assert.deepEqual(page.log, ["address /", `fetch /api/setup Bearer ${TOKEN}`, `fetch /api/snapshot Bearer ${TOKEN}`]);
  assert.equal(page.reported.length, 1);
});

test("a tab shown only after its run ended takes no setup of another program, and sends it the token once", async () => {
  // A tab opened in the background asks nothing until it is shown; by then
  // another program may hold the port. With the link alone it knows the
  // token and the fingerprint, not the mark.
  for (const mark of [OTHER_RUN, FINGERPRINT]) {
    const page = browser(LINK);
    page.document.visibilityState = "hidden";
    /** @type {any[]} */
    const views = [];
    startPage(/** @type {any} */ (page.window), (view) => views.push(view));
    await page.w.advance(10_000);
    assert.deepEqual(page.log, ["address /"]);
    page.document.visibilityState = "visible";
    page.fire("document:visibilitychange");
    await flush();
    await page.w.setup(page.w.last, SETUP, mark);
    await flush();
    await page.w.advance(60_000);
    assert.deepEqual(page.log, ["address /", `fetch /api/setup Bearer ${TOKEN}`]);
    assert.equal(views.at(-1)?.state, "no_token");
    assert.ok(views.every((view) => view.line === null && view.setup === null));
    assert.equal(page.items.size, 0, "the link is forgotten");
  }
});
