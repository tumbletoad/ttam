// The one place the page meets the browser: it hands the real window's
// objects to the token keeper and the client. Everything it calls runs under
// node with fakes.
import { createClient } from "./client.js";
import { fingerprintOf, tokenKeeper } from "./token.js";

/** @typedef {import("./client.js").View} View */

/**
 * The parts of `window` the page uses.
 * @typedef {Pick<Window, "location" | "history" | "sessionStorage" | "document" | "addEventListener" | "fetch" | "setTimeout" | "clearTimeout" | "performance" | "reportError" | "crypto">} PageWindow
 */

/**
 * Starts the page: takes the link's token and fingerprint, then asks for setup and snapshots while
 * the tab is visible. `render` gets every change and a 1 s tick. The client it gives back sends the
 * page's actions.
 * @param {PageWindow} window
 * @param {(view: View) => void} render
 */
export function startPage(window, render) {
  const { document } = window;
  const keeper = tokenKeeper({
    location: window.location,
    history: window.history,
    storage: () => window.sessionStorage,
  });
  const client = createClient({
    fetch: (path, ask) => window.fetch(path, ask),
    setTimer: (run, ms) => window.setTimeout(run, ms),
    clearTimer: (id) => window.clearTimeout(id),
    now: () => Date.now(),
    monotonic: () => window.performance.now(),
    random: () => Math.random(),
    visible: () => document.visibilityState === "visible",
    report: render,
    fault: (error) => window.reportError(error),
    forget: () => keeper.forget(),
    digest: (mark) => fingerprintOf(window.crypto.subtle, mark),
  });
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "visible") client.show();
    else client.hide();
  });
  window.addEventListener("hashchange", () => {
    const fragment = keeper.takeFragment();
    if (fragment.found) client.start(fragment.access);
  });
  client.start(keeper.load());
  return client;
}
