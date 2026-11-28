// The per-run token and the fingerprint of the run's mark. The link ttam web
// prints carries both in the fragment, which never reaches the server. They
// leave the address bar and the tab's back and forward entry before any
// request, so a shared screen does not show them; the browser's own history
// still keeps the link. The token goes with every request. The run sends its
// mark only to a request with the token, and the tab takes an answer only
// when the mark it carries hashes to the fingerprint: the link alone does not
// give the mark (docs/design.md, "The web view").

const KEY = "ttam-web-link";
const HEX = /^[0-9a-f]{64}$/;
const STORED = /^([0-9a-f]{64}) ([0-9a-f]{64})$/;

/**
 * What the link gives a tab: the token it sends and the fingerprint of the
 * mark that every answer of the run that printed it carries.
 * @typedef {{ readonly token: string, readonly fingerprint: string }} Access
 */

/**
 * The fingerprint of a mark: its SHA-256 in lowercase hex.
 * @param {Pick<SubtleCrypto, "digest">} subtle
 * @param {string} mark
 */
export async function fingerprintOf(subtle, mark) {
  const digest = new Uint8Array(await subtle.digest("SHA-256", new TextEncoder().encode(mark)));
  return Array.from(digest, (byte) => byte.toString(16).padStart(2, "0")).join("");
}

/**
 * Where the link can be: the address bar and the tab's storage. `storage`
 * may throw, as `window.sessionStorage` does when site data is blocked.
 * @typedef {object} Place
 * @property {{ readonly hash: string, readonly pathname: string, readonly search: string }} location
 * @property {{ readonly state: unknown, replaceState(data: unknown, unused: string, url: string): void }} history
 * @property {() => Pick<Storage, "getItem" | "setItem" | "removeItem">} storage
 */

/**
 * @typedef {{ found: false } | { found: true, access: Access | null }} Fragment
 * A fragment's access is null when the link is malformed: it still replaces
 * whatever the tab had.
 */

/** @param {Place} place */
export function tokenKeeper(place) {
  /** Used when storage throws, and in step with it otherwise. */
  /** @type {Access | null} */
  let memory = null;

  /**
   * Takes a `#token=…&run=…` fragment out of the address bar and keeps it.
   * @returns {Fragment}
   */
  function takeFragment() {
    const { hash, pathname, search } = place.location;
    const params = new URLSearchParams(hash.replace(/^#/, ""));
    const tokens = params.getAll("token");
    const runs = params.getAll("run");
    if (tokens.length === 0 && runs.length === 0) return { found: false };
    place.history.replaceState(place.history.state, "", pathname + search);
    const [token = ""] = tokens;
    const [fingerprint = ""] = runs;
    const whole = tokens.length === 1 && runs.length === 1 && HEX.test(token) && HEX.test(fingerprint);
    const access = whole ? { token, fingerprint } : null;
    keep(access);
    return { found: true, access };
  }

  /** @param {Access | null} access */
  function keep(access) {
    memory = access;
    try {
      const storage = place.storage();
      // Removed first, so a write that fails leaves no older run's link.
      storage.removeItem(KEY);
      if (access !== null) storage.setItem(KEY, `${access.token} ${access.fingerprint}`);
    } catch {
      // Memory holds it for this page; a reload then shows the token state.
    }
  }

  /** Drops a link the server refused or another program answered, so a reload does not send it again. */
  function forget() {
    keep(null);
  }

  /**
   * The link at page load: a fragment beats a stored link.
   * @returns {Access | null}
   */
  function load() {
    const fragment = takeFragment();
    if (fragment.found) return fragment.access;
    if (memory !== null) return memory;
    try {
      const stored = STORED.exec(place.storage().getItem(KEY) ?? "");
      return stored === null ? null : { token: /** @type {string} */ (stored[1]), fingerprint: /** @type {string} */ (stored[2]) };
    } catch {
      return null;
    }
  }

  return { load, takeFragment, forget };
}
