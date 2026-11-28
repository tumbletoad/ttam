import assert from "node:assert/strict";
import { test } from "node:test";
import { fingerprintOf, tokenKeeper } from "../token.js";
import { ACCESS, FINGERPRINT, LINK, OTHER_ACCESS, OTHER_RUN, OTHER_TOKEN, TOKEN, sha256 } from "./fakes.js";

const KEY = "ttam-web-link";
const OTHER_LINK = `#token=${OTHER_TOKEN}&run=${FINGERPRINT}`;
const kept = (/** @type {{ token: string, fingerprint: string }} */ a) => `${a.token} ${a.fingerprint}`;

/**
 * An address bar and a tab's storage.
 * @param {string} hash
 * @param {{ stored?: string, storage?: "works" | "throws" | "full" }} [options]
 */
function tab(hash, { stored, storage = "works" } = {}) {
  /** @type {Map<string, string>} */
  const items = new Map(stored === undefined ? [] : [[KEY, stored]]);
  /** @type {string[]} */
  const replaced = [];
  const location = { hash, pathname: "/", search: "" };
  const place = {
    location,
    history: {
      state: { kept: true },
      replaceState(/** @type {unknown} */ data, /** @type {string} */ _unused, /** @type {string} */ url) {
        assert.deepEqual(data, { kept: true });
        replaced.push(url);
        location.hash = "";
      },
    },
    storage() {
      if (storage === "throws") throw new DOMException("site data is blocked", "SecurityError");
      return {
        getItem: (/** @type {string} */ key) => items.get(key) ?? null,
        setItem(/** @type {string} */ key, /** @type {string} */ value) {
          if (storage === "full") throw new DOMException("full", "QuotaExceededError");
          items.set(key, value);
        },
        removeItem: (/** @type {string} */ key) => void items.delete(key),
      };
    },
  };
  return { keeper: tokenKeeper(place), items, replaced, location };
}

test("the link's token and fingerprint leave the address bar and go to storage together", () => {
  const { keeper, items, replaced, location } = tab(LINK);
  assert.deepEqual(keeper.load(), ACCESS);
  assert.deepEqual(replaced, ["/"]);
  assert.equal(location.hash, "");
  assert.equal(items.get(KEY), kept(ACCESS));
});

test("a fragment beats a stored link", () => {
  const { keeper, items } = tab(OTHER_LINK, { stored: kept(ACCESS) });
  assert.deepEqual(keeper.load(), OTHER_ACCESS);
  assert.equal(items.get(KEY), kept(OTHER_ACCESS));
});

test("a reload without a fragment uses the stored link and leaves the address alone", () => {
  const { keeper, replaced } = tab("", { stored: kept(ACCESS) });
  assert.deepEqual(keeper.load(), ACCESS);
  assert.deepEqual(replaced, []);
});

test("with storage that throws the link works and loses its fragment; a reload has no token", () => {
  for (const storage of /** @type {const} */ (["throws", "full"])) {
    const { keeper, replaced, location } = tab(LINK, { storage });
    assert.deepEqual(keeper.load(), ACCESS, storage);
    assert.deepEqual(replaced, ["/"]);
    assert.equal(location.hash, "");
    assert.deepEqual(keeper.load(), ACCESS, "memory keeps it for this page");
  }
  const reload = tab("", { storage: "throws" });
  assert.equal(reload.keeper.load(), null);
});

test("a malformed link replaces the stored one with none and still leaves the address bar", () => {
  const malformed = [
    "#token=abc&run=" + FINGERPRINT,
    `#token=${TOKEN.toUpperCase()}&run=${FINGERPRINT}`,
    `#token=${TOKEN}&token=${OTHER_TOKEN}&run=${FINGERPRINT}`,
    `#token=${TOKEN}&run=${FINGERPRINT}&run=${OTHER_RUN}`,
    "#token=&run=",
    // The token alone is no link: it would let whatever answers first name the run.
    `#token=${TOKEN}`,
    `#run=${FINGERPRINT}`,
    `#token=${TOKEN}&run=${FINGERPRINT.slice(1)}`,
  ];
  for (const hash of malformed) {
    const { keeper, items, replaced } = tab(hash, { stored: kept(ACCESS) });
    assert.equal(keeper.load(), null, hash);
    assert.deepEqual(replaced, ["/"], hash);
    assert.equal(items.has(KEY), false, hash);
  }
});

test("a fragment without a token or a fingerprint is left alone", () => {
  const { keeper, replaced } = tab("#details", { stored: kept(ACCESS) });
  assert.deepEqual(keeper.takeFragment(), { found: false });
  assert.deepEqual(keeper.load(), ACCESS);
  assert.deepEqual(replaced, []);
});

test("a stored value that is not a whole link is none", () => {
  for (const stored of ["not-a-token", TOKEN, `${TOKEN} ${FINGERPRINT} `, `${TOKEN}:${FINGERPRINT}`]) {
    assert.equal(tab("", { stored }).keeper.load(), null, stored);
  }
});

test("a later link in the same page replaces the token and the fingerprint", () => {
  const { keeper, location, items } = tab(LINK);
  keeper.load();
  location.hash = `#token=${OTHER_TOKEN}&run=${OTHER_RUN}`;
  assert.deepEqual(keeper.takeFragment(), { found: true, access: { token: OTHER_TOKEN, fingerprint: OTHER_RUN } });
  assert.equal(location.hash, "");
  assert.equal(items.get(KEY), `${OTHER_TOKEN} ${OTHER_RUN}`);
});

test("a link that cannot be stored leaves no older link behind", () => {
  const { keeper, items } = tab(LINK, { stored: kept(OTHER_ACCESS), storage: "full" });
  assert.deepEqual(keeper.load(), ACCESS);
  assert.equal(items.has(KEY), false);
});

test("a forgotten link is gone for this page and for a reload, the fingerprint with the token", () => {
  const { keeper, items } = tab(LINK);
  keeper.load();
  keeper.forget();
  assert.equal(keeper.load(), null);
  assert.equal(items.has(KEY), false);
  assert.equal(items.size, 0);

  const blocked = tab(LINK, { storage: "throws" });
  blocked.keeper.load();
  blocked.keeper.forget();
  assert.equal(blocked.keeper.load(), null);
});

test("the page's fingerprint of a mark is its SHA-256 in hex", async () => {
  for (const mark of ["", "abc", "fedcba9876543210".repeat(4), "0".repeat(64)]) {
    assert.equal(await fingerprintOf(globalThis.crypto.subtle, mark), sha256(mark), mark);
  }
});
